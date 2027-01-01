use nanocode_gatelog::{ClientId, Committed, Content, Entry, Hash, InputClass, Turn, ValueKind};
use serde_json::value::RawValue;

use crate::extract::Extract;
use crate::input::placed;
use crate::sim::{Mutation, mutated};
use crate::writer::{GateSession, GatesError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Window {
    Turns(u64),
}

impl Window {
    const fn holds(self, turn: u64, now: u64) -> bool {
        match self {
            Self::Turns(turns) => now.saturating_sub(turn) < turns,
        }
    }
}

pub(crate) const fn client(entry: &Entry) -> bool {
    matches!(entry, Entry::Input { class, .. } if !matches!(class, InputClass::Harness))
}

fn sort_and_dedup_seen(ids: &mut Vec<(u64, ClientId)>) {
    nanocode_sync::sort::sort_unstable_by(ids, |left, right| {
        left.1.cmp(&right.1).then(right.0.cmp(&left.0))
    });
    ids.dedup_by(|later, kept| later.1 == kept.1);
}

impl GateSession {
    pub fn seen_window(&self) -> Result<Vec<(u64, ClientId)>, GatesError> {
        let writer = self.writer()?;
        let (now, window) = (writer.ordinal(), self.policy().seen);
        let dedup_harness = mutated(Mutation::HarnessDeduplicated);
        let unaged = mutated(Mutation::SeenUnaged);
        let mut ids = Vec::new();
        for live in writer.live().iter() {
            match &live.entry {
                Entry::Input { class, id, .. }
                    if *class != InputClass::Harness || dedup_harness =>
                {
                    if window.holds(live.turn, now) {
                        ids.push((live.turn, *id));
                    }
                }
                Entry::Seen(held) => {
                    for &(turn, id) in held {
                        let turn = if unaged { live.turn } else { turn };
                        if window.holds(turn, now) {
                            ids.push((turn, id));
                        }
                    }
                }
                _ => {}
            }
        }
        sort_and_dedup_seen(&mut ids);
        Ok(ids)
    }

    pub fn prompts_seen(&self) -> Result<Vec<(u64, ClientId)>, GatesError> {
        let writer = self.writer()?;
        if mutated(Mutation::CompactionPromptsDropped) {
            return Ok(Vec::new());
        }
        let mut ids = Vec::new();
        let mut after_seen = false;
        for live in writer.live().iter() {
            match &live.entry {
                Entry::Input {
                    class: InputClass::Prompt,
                    id,
                    ..
                } => ids.push((live.turn, *id)),
                Entry::Seen(held) if after_seen => ids.extend_from_slice(held),
                _ => {}
            }
            after_seen = matches!(live.entry, Entry::Seen(_));
        }
        sort_and_dedup_seen(&mut ids);
        Ok(ids)
    }

    pub async fn compact(
        &mut self,
        template: Hash,
        summary: &[u8],
        mut retained: Vec<Entry>,
    ) -> Result<Committed, GatesError> {
        let origin = self.origin()?;
        let held = self.writer()?.live().len();
        if !mutated(Mutation::EventAnchorDropped) {
            retained.push(self.anchor()?);
        }
        let seen = self.seen_window()?;
        let prompts = self.prompts_seen()?;
        let missing = self.writer()?.carried_chunks();
        let bodies = if missing.is_empty() {
            Vec::new()
        } else {
            self.plain_chunks(&missing).await?
        };
        self.writing()?.compact_carrying(
            template,
            summary,
            retained,
            (seen, prompts),
            &bodies,
            |index, class, bytes| placed(class, bytes, |known| origin.first(held + index, known)),
        )?;
        self.flush().await
    }

    async fn retained(&mut self) -> Result<Vec<Entry>, GatesError> {
        let origin = self.origin()?;
        let start = self.open_start()?;
        let writer = self.writer()?;
        let open: Vec<(usize, Entry)> = (start..)
            .zip(writer.live().turn_entries(writer.ordinal()))
            .filter(|(_, live)| client(&live.entry))
            .map(|(index, live)| (index, live.into_owned().entry))
            .collect();
        let mut retained = Vec::with_capacity(open.len());
        for (index, mut entry) in open {
            if let Entry::Input { class, content, .. } = &mut entry {
                let bytes = self.bytes(content).await?;
                *content =
                    Content::Inline(placed(*class, bytes, |known| origin.first(index, known)));
            }
            retained.push(entry);
        }
        Ok(retained)
    }

    fn route(&self) -> Result<Option<Entry>, GatesError> {
        let writer = self.writer()?;
        let is_route = |entry: &Entry| {
            matches!(
                entry,
                Entry::Value {
                    what: ValueKind::Route,
                    ..
                }
            )
        };
        let carried = writer
            .live()
            .turn_entries(writer.ordinal())
            .any(|live| is_route(&live.entry))
            || writer.pending().iter().any(is_route);
        Ok(self
            .facts
            .route
            .clone()
            .filter(|_| !carried && !mutated(Mutation::CompactionRouteDropped))
            .map(|bytes| Entry::Value {
                what: ValueKind::Route,
                bytes,
            }))
    }

    #[inline(never)]
    pub(crate) fn compacted<'a>(
        &'a mut self,
        decision: &'a RawValue,
        response: &'a RawValue,
        extract: &'a dyn Extract,
    ) -> crate::GateFuture<'a, Result<Committed, GatesError>> {
        Box::pin(async move {
            let summary = extract
                .compaction(decision, response)
                .map_err(GatesError::Facts)?;
            let template = self
                .facts
                .template
                .or_else(|| self.writer().ok().and_then(|w| w.live().template()))
                .ok_or_else(|| GatesError::Facts("a compaction names no template".to_owned()))?;
            let writer = self.writer()?;
            if *writer.turn() == Turn::Pending
                && writer
                    .pending()
                    .iter()
                    .any(|entry| entry.content().is_some())
                && mutated(Mutation::CompactionFlushed)
            {
                self.writing()?.at_risk()?;
                self.flush().await?;
            }
            let mut retained = self.retained().await?;
            retained.extend(self.route()?);
            self.compact(template, &summary, retained).await
        })
    }
}
