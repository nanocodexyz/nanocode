use std::{
    any::Any,
    cell::{Cell, RefCell},
    marker::PhantomData,
    ops::Deref,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering, fence},
    },
};

use nanocode_sync::{AtomMap, SwapOption};
use nanocode_trace::{
    Event, Interest, LevelFilter, Metadata,
    span::{Attributes, Current, Id, Record},
};

pub const LAYER_SLOTS: usize = 8;

const PAGE_FIRST: usize = 32;
const PAGE_COUNT: usize = 27;
const TABLE_ENTRIES: u64 = (PAGE_FIRST as u64) * ((1 << PAGE_COUNT) - 1);
const INDEX_BITS: u32 = 32;
const INDEX_MASK: u64 = (1 << INDEX_BITS) - 1;
const FREE_SHARDS: usize = 16;

pub trait Filter: Send + Sync + 'static {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool;
    fn callsite_enabled(&self, _metadata: &'static Metadata<'static>) -> Interest {
        Interest::sometimes()
    }
    fn max_level_hint(&self) -> Option<LevelFilter> {
        None
    }
    fn on_new_span(&self, _attributes: &Attributes<'_>, _id: &Id) {}
    fn on_record(&self, _id: &Id, _values: &Record<'_>) {}
    fn on_enter(&self, _id: &Id) {}
    fn on_exit(&self, _id: &Id) {}
    fn on_close(&self, _id: &Id) {}
}

impl Filter for Box<dyn Filter> {
    fn enabled(&self, m: &Metadata<'_>) -> bool {
        (**self).enabled(m)
    }
    fn callsite_enabled(&self, m: &'static Metadata<'static>) -> Interest {
        (**self).callsite_enabled(m)
    }
    fn max_level_hint(&self) -> Option<LevelFilter> {
        (**self).max_level_hint()
    }
    fn on_new_span(&self, a: &Attributes<'_>, id: &Id) {
        (**self).on_new_span(a, id);
    }
    fn on_record(&self, id: &Id, v: &Record<'_>) {
        (**self).on_record(id, v);
    }
    fn on_enter(&self, id: &Id) {
        (**self).on_enter(id);
    }
    fn on_exit(&self, id: &Id) {
        (**self).on_exit(id);
    }
    fn on_close(&self, id: &Id) {
        (**self).on_close(id);
    }
}

pub trait Layer: Send + Sync + 'static {
    type Span: Send + Sync + 'static;

    fn register_callsite(&self, _metadata: &'static Metadata<'static>) {}
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }
    fn new_span(
        &self,
        attributes: &Attributes<'_>,
        span: &SpanRef<'_, Self::Span>,
        context: &Context<'_, Self::Span>,
    ) -> Self::Span;
    fn on_new_span(
        &self,
        _attributes: &Attributes<'_>,
        _span: &SpanRef<'_, Self::Span>,
        _context: &Context<'_, Self::Span>,
    ) {
    }
    fn on_record(
        &self,
        _span: &SpanRef<'_, Self::Span>,
        _values: &Record<'_>,
        _context: &Context<'_, Self::Span>,
    ) {
    }
    fn on_follows_from(
        &self,
        _span: &SpanRef<'_, Self::Span>,
        _follows: &SpanRef<'_, Self::Span>,
        _context: &Context<'_, Self::Span>,
    ) {
    }
    fn on_event(&self, _event: &Event<'_>, _context: &Context<'_, Self::Span>) {}
    fn on_enter(&self, _span: &SpanRef<'_, Self::Span>, _context: &Context<'_, Self::Span>) {}
    fn on_exit(&self, _span: &SpanRef<'_, Self::Span>, _context: &Context<'_, Self::Span>) {}
    fn on_close(&self, _span: &SpanRef<'_, Self::Span>, _context: &Context<'_, Self::Span>) {}
}

pub struct Filtered(Box<dyn Slot>);

impl Filtered {
    pub fn new<L: Layer, F: Filter>(layer: L, filter: F) -> Self {
        Self(Box::new(Pair {
            layer,
            filter,
            inner: None,
        }))
    }
    pub fn nested<L: Layer, I: Filter, F: Filter>(layer: L, inner: I, filter: F) -> Self {
        Self(Box::new(Pair {
            layer,
            filter,
            inner: Some(Box::new(inner)),
        }))
    }
}

struct Pair<L, F> {
    layer: L,
    filter: F,
    inner: Option<Box<dyn Filter>>,
}

trait Slot: Send + Sync {
    fn callsite_interests(&self, meta: &'static Metadata<'static>, add: &mut dyn FnMut(Interest));
    fn enabled(&self, slot: usize, meta: &Metadata<'_>) -> bool;
    fn max_level_hint(&self) -> Option<LevelFilter>;
    fn on_new_span(&self, reg: &Registry, slot: usize, attrs: &Attributes<'_>, id: &Id);
    fn on_record(&self, span: Visible<'_>, values: &Record<'_>);
    fn on_follows_from(&self, span: Visible<'_>, follows: Visible<'_>);
    fn on_event(&self, reg: &Registry, slot: usize, event: &Event<'_>);
    fn on_enter(&self, span: Visible<'_>);
    fn on_exit(&self, span: Visible<'_>);
    fn on_close(&self, span: Visible<'_>);
}

#[derive(Clone, Copy)]
struct Visible<'a>(&'a Registry, usize, &'a Entry, u64);

impl<'a> Visible<'a> {
    const fn split<D>(self) -> (SpanRef<'a, D>, Context<'a, D>) {
        (
            SpanRef::new(self.0, self.2, self.3, self.1),
            Context::new(self.0, self.1),
        )
    }
    fn outer_enabled(&self) -> bool {
        self.2.bit_enabled(2 * self.1)
    }
    fn inner_enabled(&self) -> bool {
        self.2.bit_enabled(2 * self.1 + 1)
    }
}

impl<L: Layer, F: Filter> Pair<L, F> {
    fn dispatch(
        &self,
        span: Visible<'_>,
        on_filter: impl Fn(&dyn Filter, &Id),
        on_layer: impl FnOnce(&L, &SpanRef<'_, L::Span>, &Context<'_, L::Span>),
    ) {
        if !span.outer_enabled() {
            return;
        }
        let id = Id::from_u64(span.3);
        on_filter(&self.filter, &id);
        match &self.inner {
            Some(inner) if !span.inner_enabled() => return,
            Some(inner) => on_filter(&**inner, &id),
            None => {}
        }
        let (s, c) = span.split::<L::Span>();
        on_layer(&self.layer, &s, &c);
    }

    fn new_span(&self, reg: &Registry, slot: usize, attrs: &Attributes<'_>, id: &Id) {
        let ctx = Context::<L::Span>::new(reg, slot);
        let span = ctx.span(id).expect("visible span");
        let stored: Box<dyn Any + Send + Sync> = Box::new(self.layer.new_span(attrs, &span, &ctx));
        assert!(span.entry.data[slot].swap(Some(Arc::new(stored))).is_none());
        self.layer.on_new_span(attrs, &span, &ctx);
    }
}

impl<L: Layer, F: Filter> Slot for Pair<L, F> {
    fn callsite_interests(&self, meta: &'static Metadata<'static>, add: &mut dyn FnMut(Interest)) {
        let outer = self.filter.callsite_enabled(meta);
        if !outer.is_never() {
            match &self.inner {
                None => self.layer.register_callsite(meta),
                Some(inner) => {
                    let i = inner.callsite_enabled(meta);
                    if !i.is_never() {
                        self.layer.register_callsite(meta);
                    }
                    add(i);
                }
            }
        }
        add(outer);
    }

    fn enabled(&self, slot: usize, meta: &Metadata<'_>) -> bool {
        let ok = self.filter.enabled(meta);
        set_bit(2 * slot, ok);
        if !ok {
            return true;
        }
        if let Some(inner) = &self.inner {
            let ok = inner.enabled(meta);
            set_bit(2 * slot + 1, ok);
            if !ok {
                return true;
            }
        }
        self.layer.enabled(meta)
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        self.filter.max_level_hint()
    }

    fn on_new_span(&self, reg: &Registry, slot: usize, attrs: &Attributes<'_>, id: &Id) {
        did_enable(2 * slot, || {
            self.filter.on_new_span(attrs, id);
            match &self.inner {
                None => self.new_span(reg, slot, attrs, id),
                Some(inner) => did_enable(2 * slot + 1, || {
                    inner.on_new_span(attrs, id);
                    self.new_span(reg, slot, attrs, id);
                }),
            }
        });
    }

    fn on_record(&self, span: Visible<'_>, values: &Record<'_>) {
        self.dispatch(
            span,
            |f, id| f.on_record(id, values),
            |l, s, c| l.on_record(s, values, c),
        );
    }

    fn on_follows_from(&self, span: Visible<'_>, follows: Visible<'_>) {
        if !(span.outer_enabled() && follows.outer_enabled())
            || (self.inner.is_some() && !(span.inner_enabled() && follows.inner_enabled()))
        {
            return;
        }
        let (follows, _) = follows.split::<L::Span>();
        let (span, ctx) = span.split::<L::Span>();
        self.layer.on_follows_from(&span, &follows, &ctx);
    }

    fn on_event(&self, reg: &Registry, slot: usize, event: &Event<'_>) {
        let deliver = || {
            self.layer
                .on_event(event, &Context::<L::Span>::new(reg, slot))
        };
        did_enable(2 * slot, || match &self.inner {
            None => deliver(),
            Some(_) => did_enable(2 * slot + 1, deliver),
        });
    }

    fn on_enter(&self, span: Visible<'_>) {
        self.dispatch(span, Filter::on_enter, Layer::on_enter);
    }
    fn on_exit(&self, span: Visible<'_>) {
        self.dispatch(span, Filter::on_exit, Layer::on_exit);
    }
    fn on_close(&self, span: Visible<'_>) {
        self.dispatch(span, Filter::on_close, Layer::on_close);
    }
}

fn set_bit(bit: usize, enabled: bool) {
    FILTERING.with(|f| {
        let m = f.get();
        let mask = 1 << bit;
        f.set(if enabled { m & !mask } else { m | mask });
    });
}

fn did_enable(bit: usize, run: impl FnOnce()) {
    let m = FILTERING.with(Cell::get);
    if m & (1 << bit) == 0 {
        run();
    } else {
        FILTERING.with(|f| f.set(m & !(1 << bit)));
    }
}

thread_local! {
    static FILTERING: Cell<u64> = const { Cell::new(0) };
    static STACKS: RefCell<Vec<(u64, Vec<(Id, bool)>)>> = const { RefCell::new(Vec::new()) };
    static FREE_SHARD: usize = NEXT_FREE_SHARD.fetch_add(1, Ordering::Relaxed) % FREE_SHARDS;
}

static NEXT_FREE_SHARD: AtomicUsize = AtomicUsize::new(0);
static NEXT_REGISTRY: AtomicU64 = AtomicU64::new(0);

struct Paged<T>([OnceLock<Box<[T]>>; PAGE_COUNT]);

impl<T: Default> Paged<T> {
    fn new() -> Self {
        Self(std::array::from_fn(|_| OnceLock::new()))
    }
    fn locate(index: u64) -> (usize, usize) {
        assert!(index < TABLE_ENTRIES);
        let first = PAGE_FIRST as u64;
        let page = (u64::BITS - 1 - (index / first + 1).leading_zeros()) as usize;
        (
            page,
            usize::try_from(index - first * ((1 << page) - 1)).expect("offset"),
        )
    }
    fn entry(&self, index: u64) -> &T {
        let (page, offset) = Self::locate(index);
        &self.0[page].get_or_init(|| (0..PAGE_FIRST << page).map(|_| T::default()).collect())
            [offset]
    }
    fn existing(&self, index: u64) -> Option<&T> {
        let (page, offset) = Self::locate(index);
        self.0[page].get().map(|e| &e[offset])
    }
}

type SpanData = Arc<Box<dyn Any + Send + Sync>>;

#[repr(align(128))]
struct FreeShard(AtomicU64);

#[repr(align(128))]
struct Entry {
    generation: AtomicU32,
    references: AtomicUsize,
    metadata: AtomicU32,
    parent: AtomicU64,
    filter_map: AtomicU64,
    data: [SwapOption<Box<dyn Any + Send + Sync>>; LAYER_SLOTS],
    next_free: AtomicU32,
}

impl Default for Entry {
    fn default() -> Self {
        Self {
            generation: AtomicU32::new(0),
            references: AtomicUsize::new(0),
            metadata: AtomicU32::new(0),
            parent: AtomicU64::new(0),
            filter_map: AtomicU64::new(0),
            data: std::array::from_fn(|_| SwapOption::empty()),
            next_free: AtomicU32::new(0),
        }
    }
}

impl Entry {
    fn is_enabled_for(&self, slot: usize) -> bool {
        self.filter_map.load(Ordering::Relaxed) & (0b11 << (2 * slot)) == 0
    }
    fn bit_enabled(&self, bit: usize) -> bool {
        self.filter_map.load(Ordering::Relaxed) & (1 << bit) == 0
    }
    fn parent(&self) -> Option<Id> {
        let p = self.parent.load(Ordering::Relaxed);
        (p != 0).then(|| Id::from_u64(p))
    }
}

struct Callsites {
    metadata: Paged<OnceLock<&'static Metadata<'static>>>,
    next: AtomicU64,
    by_address: AtomMap<usize, u32>,
}

impl Callsites {
    fn intern(&self, meta: &'static Metadata<'static>) -> u32 {
        let addr = std::ptr::from_ref(meta).addr();
        if let Some(i) = self.by_address.get(&addr) {
            return i;
        }
        let i = self.next.fetch_add(1, Ordering::Relaxed);
        assert!(self.metadata.entry(i).set(meta).is_ok());
        let i = u32::try_from(i).expect("callsite index");
        self.by_address.insert(addr, i);
        i
    }
    fn get(&self, index: u32) -> &'static Metadata<'static> {
        self.metadata
            .existing(u64::from(index))
            .and_then(OnceLock::get)
            .expect("callsite")
    }
}

struct Table {
    entries: Paged<Entry>,
    unused: AtomicU64,
    free: [FreeShard; FREE_SHARDS],
}

impl Table {
    fn new() -> Self {
        Self {
            entries: Paged::new(),
            unused: AtomicU64::new(0),
            free: std::array::from_fn(|_| FreeShard(AtomicU64::new(0))),
        }
    }

    fn insert(&self, metadata: u32, parent: Option<Id>, filter_map: u64) -> Id {
        let own = FREE_SHARD.with(|s| *s);
        let index = (0..FREE_SHARDS)
            .find_map(|o| self.pop_shard((own + o) % FREE_SHARDS))
            .unwrap_or_else(|| {
                let i = self.unused.fetch_add(1, Ordering::Relaxed);
                assert!(i < TABLE_ENTRIES, "Unable to allocate another span");
                i
            });
        let e = self.entries.entry(index);
        let generation = u64::from(e.generation.load(Ordering::Acquire));
        e.metadata.store(metadata, Ordering::Relaxed);
        e.parent
            .store(parent.as_ref().map_or(0, Id::into_u64), Ordering::Relaxed);
        e.filter_map.store(filter_map, Ordering::Relaxed);
        assert_eq!(e.references.swap(1, Ordering::Release), 0);
        Id::from_u64((generation << INDEX_BITS) | (index + 1))
    }

    fn get(&self, id: &Id) -> Option<&Entry> {
        let raw = id.into_u64();
        let index = (raw & INDEX_MASK).checked_sub(1)?;
        let e = (index < TABLE_ENTRIES)
            .then(|| self.entries.existing(index))
            .flatten()?;
        (u64::from(e.generation.load(Ordering::Acquire)) == raw >> INDEX_BITS).then_some(e)
    }

    fn remove(&self, id: &Id, e: &Entry) {
        for d in &e.data {
            if d.load().is_some() {
                drop(d.swap(None));
            }
        }
        assert_eq!(
            u64::from(e.generation.fetch_add(1, Ordering::AcqRel)),
            id.into_u64() >> INDEX_BITS
        );
        let index = (id.into_u64() & INDEX_MASK) - 1;
        let free = &self.free[FREE_SHARD.with(|s| *s)].0;
        let mut head = free.load(Ordering::Acquire);
        loop {
            e.next_free.store(
                u32::try_from(head & INDEX_MASK).expect("u32"),
                Ordering::Release,
            );
            let next =
                (((head >> INDEX_BITS).wrapping_add(1) & INDEX_MASK) << INDEX_BITS) | (index + 1);
            match free.compare_exchange_weak(head, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return,
                Err(actual) => head = actual,
            }
        }
    }

    fn pop_shard(&self, shard: usize) -> Option<u64> {
        let free = &self.free[shard].0;
        let mut head = free.load(Ordering::Acquire);
        loop {
            let index = (head & INDEX_MASK).checked_sub(1)?;
            let next = u64::from(self.entries.entry(index).next_free.load(Ordering::Acquire));
            let val = (((head >> INDEX_BITS).wrapping_add(1) & INDEX_MASK) << INDEX_BITS) | next;
            match free.compare_exchange_weak(head, val, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Some(index),
                Err(actual) => head = actual,
            }
        }
    }
}

pub struct Registry {
    spans: Table,
    callsites: Callsites,
    slots: Box<[Option<Filtered>]>,
    key: u64,
}

impl Registry {
    #[must_use]
    pub fn new<const SLOTS: usize>(slots: [Option<Filtered>; SLOTS]) -> Self {
        assert!(
            SLOTS <= LAYER_SLOTS,
            "a registry holds at most {LAYER_SLOTS} layers, not {SLOTS}"
        );
        Self {
            spans: Table::new(),
            callsites: Callsites {
                metadata: Paged::new(),
                next: AtomicU64::new(0),
                by_address: AtomMap::new(),
            },
            slots: Box::new(slots),
            key: NEXT_REGISTRY.fetch_add(1, Ordering::Relaxed),
        }
    }

    fn has_filters(&self) -> bool {
        self.slots.iter().any(Option::is_some)
    }

    fn present(&self) -> impl DoubleEndedIterator<Item = (usize, &dyn Slot)> {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(s, l)| l.as_ref().map(|l| (s, &*l.0)))
    }

    pub fn data<D: Send + Sync + 'static, R>(
        &self,
        id: &Id,
        read: impl FnOnce(&D) -> R,
    ) -> Option<R> {
        let data = self.spans.get(id)?.data.iter().find_map(|d| {
            let d = d.load_full()?;
            d.downcast_ref::<D>().is_some().then_some(d)
        })?;
        Some(read(data.downcast_ref::<D>().expect("typed")))
    }

    fn with_stack<R>(&self, f: impl FnOnce(Option<&mut Vec<(Id, bool)>>) -> R) -> R {
        STACKS.with(|s| {
            let mut s = s.borrow_mut();
            f(s.iter_mut().find(|(k, _)| *k == self.key).map(|(_, v)| v))
        })
    }

    fn current_id(&self) -> Option<Id> {
        self.with_stack(|s| s?.iter().rev().find(|(_, d)| !d).map(|(id, _)| id.clone()))
    }

    fn current_visible(&self, slot: usize) -> Option<(Id, &Entry)> {
        let cur = self.current_id()?;
        let e = self.spans.get(&cur)?;
        if e.is_enabled_for(slot) {
            return Some((cur, e));
        }
        let entered: Vec<_> = self.with_stack(|s| {
            s.map_or_else(Vec::new, |s| {
                s.iter()
                    .rev()
                    .filter(|(_, d)| !d)
                    .map(|(id, _)| id.clone())
                    .collect()
            })
        });
        entered.into_iter().find_map(|id| {
            let e = self.spans.get(&id)?;
            e.is_enabled_for(slot).then_some((id, e))
        })
    }

    fn release(&self, id: &Id) -> Option<Option<Id>> {
        let e = match self.spans.get(id) {
            Some(e) => e,
            None if std::thread::panicking() => return None,
            None => panic!("tried to drop a ref to {id:?}, but no such span exists!"),
        };
        let refs = e.references.fetch_sub(1, Ordering::Release);
        if !std::thread::panicking() {
            assert!(refs < usize::MAX, "reference count overflow!");
        }
        if refs > 1 {
            return None;
        }
        fence(Ordering::Acquire);
        for (slot, layer) in self.present() {
            layer.on_close(Visible(self, slot, e, id.into_u64()));
        }
        let parent = e.parent();
        self.spans.remove(id, e);
        Some(parent)
    }

    fn for_span(&self, span: &Id, mut run: impl FnMut(&dyn Slot, Visible<'_>)) {
        if let Some(e) = self.spans.get(span) {
            for (slot, layer) in self.present() {
                run(layer, Visible(self, slot, e, span.into_u64()));
            }
        }
    }
}

impl nanocode_trace::Subscriber for Registry {
    fn register_callsite(&self, meta: &'static Metadata<'static>) -> Interest {
        let mut combined: Option<Interest> = None;
        for (_, slot) in self.present().rev() {
            slot.callsite_interests(meta, &mut |interest| {
                combined = Some(match combined.take() {
                    None => interest,
                    Some(c)
                        if (c.is_always() && !interest.is_always())
                            || (c.is_never() && !interest.is_never()) =>
                    {
                        Interest::sometimes()
                    }
                    Some(c) => c,
                });
            });
        }
        let mut interest = if self.has_filters() {
            combined.unwrap_or_else(Interest::always)
        } else {
            Interest::always()
        };
        for d in 1..=self.slots.len() {
            if self.slots[d - 1].is_none()
                && interest.is_never()
                && (d == 1 || self.slots[..d - 1].iter().any(Option::is_some))
            {
                interest = Interest::sometimes();
            }
        }
        interest
    }

    fn enabled(&self, meta: &Metadata<'_>) -> bool {
        for (slot, layer) in self.present().rev() {
            if !layer.enabled(slot, meta) {
                FILTERING.with(|f| f.set(0));
                return false;
            }
        }
        !self.has_filters() || FILTERING.with(Cell::get) != u64::MAX
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        let mut hint = None;
        for d in 1..=self.slots.len() {
            let layer = self.slots[d - 1].as_ref();
            let outer = layer.map_or(Some(LevelFilter::OFF), |l| l.0.max_level_hint());
            let inner = &self.slots[..d - 1];
            let (has, in_has) = (layer.is_some(), d == 1 || inner.iter().any(Option::is_some));
            hint = if d == 1 {
                outer
            } else if has && in_has {
                Some(outer?.max(hint?))
            } else if (has && hint.is_none()) || (in_has && outer.is_none()) {
                None
            } else if !has {
                outer.max(Some(hint?))
            } else if inner.iter().any(Option::is_none) && hint == Some(LevelFilter::OFF) {
                outer
            } else {
                outer.max(hint)
            };
        }
        hint
    }

    fn new_span(&self, attrs: &Attributes<'_>) -> Id {
        let parent = if attrs.is_root() {
            None
        } else if attrs.is_contextual() {
            self.current_span().id().map(|id| self.clone_span(id))
        } else {
            attrs.parent().map(|id| self.clone_span(id))
        };
        let id = self.spans.insert(
            self.callsites.intern(attrs.metadata()),
            parent,
            FILTERING.with(Cell::get),
        );
        for (slot, layer) in self.present() {
            layer.on_new_span(self, slot, attrs, &id);
        }
        id
    }

    fn record(&self, span: &Id, values: &Record<'_>) {
        self.for_span(span, |l, v| l.on_record(v, values));
    }

    fn record_follows_from(&self, span: &Id, follows: &Id) {
        if let (Some(e), Some(fe)) = (self.spans.get(span), self.spans.get(follows)) {
            for (slot, layer) in self.present() {
                layer.on_follows_from(
                    Visible(self, slot, e, span.into_u64()),
                    Visible(self, slot, fe, follows.into_u64()),
                );
            }
        }
    }

    fn event(&self, event: &Event<'_>) {
        for (slot, layer) in self.present() {
            layer.on_event(self, slot, event);
        }
    }

    fn enter(&self, span: &Id) {
        STACKS.with(|s| {
            let mut s = s.borrow_mut();
            let pos = s
                .iter()
                .position(|(k, _)| *k == self.key)
                .unwrap_or_else(|| {
                    s.push((self.key, Vec::new()));
                    s.len() - 1
                });
            let dup = s[pos].1.iter().any(|(e, _)| e == span);
            s[pos].1.push((span.clone(), dup));
        });
        self.for_span(span, |slot, v| slot.on_enter(v));
    }

    fn exit(&self, span: &Id) {
        STACKS.with(|s| {
            let mut s = s.borrow_mut();
            if let Some(pos) = s.iter().position(|(k, _)| *k == self.key) {
                if let Some(i) = s[pos].1.iter().rposition(|(e, _)| e == span) {
                    s[pos].1.remove(i);
                }
                if s[pos].1.is_empty() {
                    s.swap_remove(pos);
                }
            }
        });
        self.for_span(span, |slot, v| slot.on_exit(v));
    }

    fn clone_span(&self, id: &Id) -> Id {
        let e = self.spans.get(id).unwrap_or_else(|| {
            panic!(
                "tried to clone {id:?}, but no span exists with that ID\nThis may be caused by consuming a parent span (`parent: span`) rather than borrowing it (`parent: &span`)."
            )
        });
        assert_ne!(
            e.references.fetch_add(1, Ordering::Relaxed),
            0,
            "tried to clone a span ({id:?}) that already closed"
        );
        id.clone()
    }

    fn current_span(&self) -> Current {
        let Some(id) = self.current_id() else {
            return Current::none();
        };
        self.spans.get(&id).map_or_else(Current::none, |e| {
            Current::new(id, self.callsites.get(e.metadata.load(Ordering::Relaxed)))
        })
    }

    fn try_close(&self, id: Id) -> bool {
        let Some(mut parent) = self.release(&id) else {
            return false;
        };
        while let Some(next) = parent {
            parent = self.release(&next).flatten();
        }
        true
    }
}

pub struct Context<'a, D>(&'a Registry, usize, PhantomData<fn() -> D>);

impl<'a, D> Context<'a, D> {
    const fn new(reg: &'a Registry, slot: usize) -> Self {
        Self(reg, slot, PhantomData)
    }

    #[must_use]
    pub fn current_span(&self) -> Current {
        nanocode_trace::Subscriber::current_span(self.0)
    }

    #[must_use]
    pub fn span(&self, id: &Id) -> Option<SpanRef<'a, D>> {
        let e = self.0.spans.get(id)?;
        e.is_enabled_for(self.1)
            .then(|| SpanRef::new(self.0, e, id.into_u64(), self.1))
    }

    #[must_use]
    pub fn lookup_current(&self) -> Option<SpanRef<'a, D>> {
        let (id, e) = self.0.current_visible(self.1)?;
        Some(SpanRef::new(self.0, e, id.into_u64(), self.1))
    }

    #[must_use]
    pub fn event_span(&self, event: &Event<'_>) -> Option<SpanRef<'a, D>> {
        if event.is_root() {
            None
        } else if event.is_contextual() {
            self.lookup_current()
        } else {
            event.parent().and_then(|id| self.span(id))
        }
    }

    #[must_use]
    pub fn event_scope(&self, event: &Event<'_>) -> Option<Scope<'a, D>> {
        Some(self.event_span(event)?.scope())
    }
}

pub struct SpanRef<'a, D> {
    registry: &'a Registry,
    entry: &'a Entry,
    id: u64,
    slot: usize,
    span: PhantomData<fn() -> D>,
}

impl<'a, D> SpanRef<'a, D> {
    const fn new(registry: &'a Registry, entry: &'a Entry, id: u64, slot: usize) -> Self {
        Self {
            registry,
            entry,
            id,
            slot,
            span: PhantomData,
        }
    }

    #[must_use]
    pub const fn id(&self) -> Id {
        Id::from_u64(self.id)
    }

    #[must_use]
    pub fn metadata(&self) -> &'static Metadata<'static> {
        self.registry
            .callsites
            .get(self.entry.metadata.load(Ordering::Relaxed))
    }

    #[must_use]
    pub fn name(&self) -> &'static str {
        self.metadata().name()
    }

    #[must_use]
    pub fn parent(&self) -> Option<Self> {
        let mut id = self.entry.parent()?;
        loop {
            let e = self.registry.spans.get(&id)?;
            if e.is_enabled_for(self.slot) {
                return Some(Self::new(self.registry, e, id.into_u64(), self.slot));
            }
            id = e.parent()?;
        }
    }

    #[must_use]
    pub fn scope(&self) -> Scope<'a, D> {
        Scope(self.registry, Some(self.id()), self.slot, PhantomData)
    }
}

impl<D: 'static> SpanRef<'_, D> {
    #[must_use]
    pub fn data(&self) -> Option<Data<D>> {
        let d = self.entry.data[self.slot].load_full()?;
        assert!(d.downcast_ref::<D>().is_some());
        Some(Data(d, PhantomData))
    }
}

pub struct Data<D>(SpanData, PhantomData<fn() -> D>);

impl<D: 'static> Deref for Data<D> {
    type Target = D;
    fn deref(&self) -> &D {
        self.0.downcast_ref::<D>().expect("span data")
    }
}

pub struct Scope<'a, D>(&'a Registry, Option<Id>, usize, PhantomData<fn() -> D>);

impl<'a, D> Scope<'a, D> {
    pub fn from_root(self) -> std::iter::Rev<std::vec::IntoIter<SpanRef<'a, D>>> {
        self.collect::<Vec<_>>().into_iter().rev()
    }
}

impl<'a, D> Iterator for Scope<'a, D> {
    type Item = SpanRef<'a, D>;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let id = self.1.take()?;
            let e = self.0.spans.get(&id)?;
            self.1 = e.parent();
            if e.is_enabled_for(self.2) {
                return Some(SpanRef::new(self.0, e, id.into_u64(), self.2));
            }
        }
    }
}
