use super::*;
use crate::{
    FrozenWireProfile, MessageDigests, MessageResponse, MessageView,
    durability::{
        ClaudeCourse, ClaudeDecision as D, ClaudeFacts, ClaudeFold, Referenced, Rendering,
        content_ref, tool_output_raw,
    },
    durability_rt::{
        EncodedPayload,
        facts::{Decision, Digest, EffectResult, Fact, ModelOut},
    },
    sim::{Mutation, mutated},
};
use nanocode_durability_core::{Error as DurabilityError, PayloadPart};
use std::ops::Range;

fn raw(value: &impl Serialize) -> Result<Box<serde_json::value::RawValue>> {
    serde_json::value::to_raw_value(value).map_err(provider_error)
}

fn conv_idx(n: usize) -> Result<u32> {
    u32::try_from(n).map_err(|_| provider_error("a conversation outgrows u32"))
}

pub(super) struct SyncedHead {
    generation: u64,
    template: MessagesRequest,
    tokens: u64,
    rendering: Option<Rendering>,
}

fn folded_template(template: &MessagesRequest) -> MessagesRequest {
    let mut t = template.clone();
    t.messages.clear();
    (t.container, t.tool_choice) = (None, None);
    if t.diagnostics.is_some() {
        t.diagnostics = Some(Value::Object(serde_json::Map::new()));
    }
    t
}

fn owned(view: MessageView<'_>) -> Message {
    match view {
        MessageView::Borrowed(m) => m.clone(),
        MessageView::Shared(m) => Arc::unwrap_or_clone(m),
    }
}

fn changed_runs(
    folded: &[Option<Digest>],
    live: &[Digest],
    prefix: usize,
    suffix: usize,
) -> Vec<(Range<usize>, Range<usize>)> {
    let (fe, le) = (folded.len() - suffix, live.len() - suffix);
    if fe - prefix != le - prefix {
        return vec![(prefix..fe, prefix..le)];
    }
    let mut runs: Vec<(Range<usize>, Range<usize>)> = Vec::new();
    for at in prefix..fe {
        if folded[at].as_ref() == Some(&live[at]) {
            continue;
        }
        match runs.last_mut() {
            Some((f, l)) if f.end == at => (f.end, l.end) = (at + 1, at + 1),
            _ => runs.push((at..at + 1, at..at + 1)),
        }
    }
    assert!(
        runs.iter().all(|(f, l)| f == l),
        "an aligned run replaces the same positions"
    );
    runs
}

fn admission(queued: Option<(usize, Range<usize>)>, mut msg: Message) -> Result<D> {
    let Some((input, within)) = queued else {
        return Ok(D::Message(msg));
    };
    let input = u32::try_from(input).map_err(|_| provider_error("queued inputs outgrow u32"))?;
    let after = msg.content.split_off(within.end);
    msg.content.truncate(within.start);
    Ok(if msg.content.is_empty() && after.is_empty() {
        D::Admitted { input }
    } else {
        D::Admit {
            input,
            before: msg.content,
            after,
        }
    })
}

fn result_of(id: &str) -> impl FnOnce(&ClaudeFold) -> Option<ContentBlock> + Send + 'static {
    let id = id.to_owned();
    move |f| f.result(&id)
}

fn plain_model_out(
    turn: &str,
    response: &MessageResponse,
) -> Result<Fact<Box<serde_json::value::RawValue>, D>> {
    Ok(Fact::ModelOut(ModelOut {
        turn: turn.to_owned(),
        response: raw(response)?,
        content: None,
        duration_ns: None,
        attempt: None,
        time_to_first_event_ns: None,
        time_to_first_output_ns: None,
        replayed: false,
    }))
}

async fn call_open(facts: &ClaudeFacts, id: &str) -> Result<bool> {
    let id = id.to_owned();
    facts
        .read(move |f| f.open_call(&id).is_some_and(|c| c.intended && !c.output))
        .await
}

async fn append_facts(
    turn: &str,
    facts: &ClaudeFacts,
    msgs: impl IntoIterator<Item = Message>,
    indexed: bool,
) -> Result<()> {
    let admits = facts.facts_only();
    for msg in msgs {
        if admits && !mutated(Mutation::FactsAdmittedStale) {
            facts
                .decide_with(turn, move |f| admission(f.admits(&msg), msg).map(Some))
                .await?;
            continue;
        }
        let (queued, msg) = facts
            .read(move |f| {
                let q = if admits && !indexed {
                    f.admits(&msg)
                } else {
                    f.queued()
                        .position(|q| *q == msg)
                        .map(|i| (i, 0..msg.content.len()))
                };
                (q, msg)
            })
            .await?;
        facts.decide(turn, admission(queued, msg)?).await?;
    }
    Ok(())
}

impl State {
    pub(super) fn facts(&self) -> Option<&ClaudeFacts> {
        self.policy.as_deref()?.facts()
    }

    pub(super) fn archives_compacted(&self) -> bool {
        self.facts().is_none_or(|f| !f.facts_only())
    }

    async fn with_loaded<R>(
        &self,
        msgs: &[HistoryMessage],
        f: impl FnOnce(&[HistoryMessage]) -> R,
    ) -> Result<R> {
        let loaded = if msgs.iter().any(HistoryMessage::is_unloaded) {
            self.load_stored(msgs).await?
        } else {
            Vec::new()
        };
        let out = f(msgs);
        Self::unload_stored(loaded);
        Ok(out)
    }

    #[inline(never)]
    pub(super) fn sync_facts<'a>(
        &'a self,
        turn: &'a str,
        template_profile: (&'a MessagesRequest, Option<&'a FrozenWireProfile>),
        carried: (Option<&'a str>, Option<&'a str>),
        messages: &'a history::History,
        conversation: &'a Conversation,
    ) -> AgentFuture<'a, Result<()>> {
        Box::pin(async move {
            let Some(facts) = self.facts() else {
                return Ok(());
            };
            let (tpl, wp) = template_profile;
            let facts_only = facts.facts_only();
            let standing_in = if facts_only {
                #[cfg(not(nanocode_gates_only))]
                if conversation.code_call_pages.is_some() {
                    return Err(provider_error(
                        "a facts-only Claude session keeps every code round in memory",
                    ));
                }
                Some((self.course(conversation), self.standing_tasks()?))
            } else {
                None
            };
            let tokens = self
                .tool_result_tokens
                .map_or(TOOL_RESULT_TOKEN_LIMIT, std::num::NonZeroU64::get);
            let policy = self.render_policy();
            let generation = facts.generation();
            let cached = self.facts_head.take();
            let plain_tpl = tpl.messages.is_empty()
                && tpl.container.is_none()
                && tpl.tool_choice.is_none()
                && tpl.diagnostics.is_none();
            let head_ok = plain_tpl
                && cached.as_ref().is_some_and(|h| {
                    h.generation == generation
                        && h.tokens == tokens
                        && h.template == *tpl
                        && match (&h.rendering, facts_only) {
                            (Some(k), true) => k.policy == policy && wp == Some(&k.wire_profile),
                            (None, false) => true,
                            _ => false,
                        }
                });
            let check_head = if head_ok {
                None
            } else {
                let rendering = if facts_only {
                    let msg = "a facts-only Claude session renders from a frozen wire profile";
                    let wire_profile = wp.cloned().ok_or_else(|| provider_error(msg))?;
                    Some(Rendering {
                        policy,
                        wire_profile,
                    })
                } else {
                    None
                };
                Some((folded_template(tpl), rendering))
            };
            let (container, prev_id) = carried;
            let diagnosed = tpl.diagnostics.is_some();
            let owned_carried = (container.map(str::to_owned), prev_id.map(str::to_owned));
            let stamp = messages.wire_stamp();
            let ((stale, uncarried, checked_head, indexed, unrendered, at, standing_out), stamped) =
                facts
                    .sync_probe(stamp, messages.len(), move |fold| {
                        let (c, p) = owned_carried;
                        let stale = check_head.as_ref().is_some_and(|(t, r)| {
                            fold.template() != Some((t, tokens)) || fold.rendering() != r.as_ref()
                        });
                        let standing = standing_in.map(|(course, tasks)| {
                            let tasks = tasks.and_then(|(fresh, t)| {
                                fold.tasks().map_or(!fresh, |k| *k != t).then_some(t)
                            });
                            (
                                (*fold.course() != course).then_some(course),
                                tasks,
                                fold.code_rounds_total(),
                            )
                        });
                        let c_diff = fold.container() != c.as_deref();
                        let p_diff = diagnosed && fold.previous_message_id() != p.as_deref();
                        (
                            stale,
                            c_diff || p_diff,
                            check_head,
                            fold.indexed(),
                            fold.unrendered(),
                            fold.messages_len(),
                            standing,
                        )
                    })
                    .await?;
            let indexes = !facts_only
                && self.memory_budget.is_some()
                && crate::formats::writes(crate::formats::INDEXED_FOLD);
            let mut changed = false;
            if indexes && !indexed {
                facts.decide(turn, D::Indexed).await?;
                changed = true;
            }
            if let Some((request, rendering)) = checked_head {
                let mut head = SyncedHead {
                    generation: facts.generation(),
                    template: request.clone(),
                    tokens,
                    rendering: rendering.clone(),
                };
                if stale {
                    let d = match rendering {
                        Some(r) => D::Rendering {
                            request,
                            tool_result_tokens: tokens,
                            policy: r.policy,
                            wire_profile: r.wire_profile,
                        },
                        None => D::Template {
                            request,
                            tool_result_tokens: tokens,
                        },
                    };
                    facts.decide(turn, d).await?;
                    head.generation = facts.generation();
                    changed = true;
                }
                self.facts_head.put(head);
            } else if let Some(head) = cached {
                self.facts_head.put(head);
            }
            if uncarried {
                let d = D::Carried {
                    container: container.map(str::to_owned),
                    previous_message_id: prev_id.map(str::to_owned),
                };
                facts.decide(turn, d).await?;
                changed = true;
            }
            if let Some((course, tasks, written)) = standing_out {
                for d in [course.map(D::Course), tasks.map(D::Tasks)]
                    .into_iter()
                    .flatten()
                {
                    facts.decide(turn, d).await?;
                    changed = true;
                }
                let (held, omitted) = (
                    conversation.code_calls.len(),
                    conversation.code_calls_omitted_rounds,
                );
                let total = omitted + held as u64;
                if total != written {
                    let added = total
                        .checked_sub(written)
                        .ok_or_else(|| provider_error("Claude code rounds count backwards"))?;
                    let carried = usize::try_from(added).map_or(held, |a| a.min(held));
                    let slice = &conversation.code_calls[held - carried..];
                    let rounds = slice
                        .iter()
                        .map(serde_json::to_value)
                        .collect::<serde_json::Result<Vec<_>>>()
                        .map_err(provider_error)?;
                    facts
                        .decide(
                            turn,
                            D::CodeCalls {
                                total,
                                omitted,
                                rounds,
                            },
                        )
                        .await?;
                    changed = true;
                }
            }
            self.render_facts(
                turn,
                facts,
                messages,
                (!changed).then_some((unrendered, at)),
            )
            .await?;
            let stamped = if changed {
                facts.synced_known(stamp, messages.len()).await?
            } else {
                stamped
            };
            let (known, wires) = match stamped {
                Some(k) => (k, None),
                None => {
                    let w: Vec<_> = messages.iter().map(HistoryMessage::wire).collect();
                    let s = facts.take_synced().await?;
                    let k = s.iter().zip(&w).take_while(|(a, b)| a == b).count();
                    (k, Some(w))
                }
            };
            let is_indexed = indexes || indexed;
            if is_indexed {
                self.splice_indexed(turn, facts, known, &messages[known..])
                    .await?;
            } else {
                let live = self
                    .with_loaded(&messages[known..], |ms| {
                        ms.iter().map(HistoryMessage::view).collect()
                    })
                    .await?;
                self.splice_facts(turn, facts, known, live).await?;
            }
            match wires {
                Some(w) => facts.put_synced(Some(stamp), w).await?,
                None => {
                    let added = messages[known..].iter().map(HistoryMessage::wire).collect();
                    facts.extend_synced(stamp, added).await?;
                }
            }
            if !is_indexed && facts_only && self.memory_budget.is_some() {
                let start = known.min(self.facts_held.load(Ordering::Acquire));
                let held = messages[start..]
                    .iter()
                    .enumerate()
                    .fold(None, |u, (i, m)| {
                        let h = m.hold_indexed();
                        u.or((!h).then_some(start + i))
                    })
                    .unwrap_or(messages.len());
                assert!(
                    held >= start && held <= messages.len(),
                    "settled holds lie within history"
                );
                self.facts_held.store(held, Ordering::Release);
            }
            Ok(())
        })
    }

    pub(super) async fn pin_facts(&self) -> Result<()> {
        match self.facts().filter(|f| f.facts_only()) {
            Some(f) => f.pin().await,
            None => Ok(()),
        }
    }

    pub(super) async fn render_round(&self, turn: &str, messages: &[HistoryMessage]) -> Result<()> {
        match self.facts() {
            Some(f) => self.render_facts(turn, f, messages, None).await,
            None => Ok(()),
        }
    }

    async fn render_facts(
        &self,
        turn: &str,
        facts: &ClaudeFacts,
        messages: &[HistoryMessage],
        known: Option<(Vec<String>, usize)>,
    ) -> Result<()> {
        let (unrendered, at) = match known {
            Some(pair) => pair,
            None => facts.read(|f| (f.unrendered(), f.messages_len())).await?,
        };
        if unrendered.is_empty() {
            return Ok(());
        }
        let Some(msg) = messages.get(at) else {
            return Ok(());
        };
        let res = self
            .with_loaded(std::slice::from_ref(msg), |ms| ms[0].view())
            .await?;
        for id in unrendered {
            let found = res.content.iter().find(
                |b| matches!(b, ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == &id),
            );
            if let Some(block) = found {
                facts.decide(turn, D::Rendered(block.clone())).await?;
            }
        }
        Ok(())
    }

    async fn splice_facts(
        &self,
        turn: &str,
        facts: &ClaudeFacts,
        known: usize,
        live: Vec<MessageView<'static>>,
    ) -> Result<()> {
        let (prefix, suffix, folded, open, mut live) = facts
            .read(move |fold| {
                let views: Vec<&Message> = live.iter().map(|v| &**v).collect();
                let (p, s, f) = fold.shared_ends(known, &views);
                (p, s, f, !fold.unrendered().is_empty(), live)
            })
            .await?;
        if prefix == folded && !open {
            return append_facts(turn, facts, live.into_iter().skip(prefix).map(owned), false)
                .await;
        }
        live.truncate(live.len() - suffix);
        let d = D::Splice {
            from: conv_idx(known + prefix)?,
            to: conv_idx(known + folded - suffix)?,
            messages: live.split_off(prefix).into_iter().map(owned).collect(),
        };
        facts.decide(turn, d).await.map(drop)
    }

    pub(super) async fn typed_messages(&self, messages: &[HistoryMessage]) -> Result<Vec<Message>> {
        let typed = self
            .with_loaded(messages, |ms| {
                ms.iter()
                    .map(|m| m.clone().into_message())
                    .collect::<Vec<_>>()
            })
            .await?;
        assert_eq!(
            typed.len(),
            messages.len(),
            "every message has its typed form"
        );
        Ok(typed)
    }

    async fn sent_digests(&self, messages: &[HistoryMessage]) -> Result<Vec<Digest>> {
        let encode = |m: &Message| serde_json::to_string(m).map_err(ClaudeError::from);
        let mut live = Vec::with_capacity(messages.len());
        for msg in messages {
            let d = if msg.reaches_wire_uncleared() {
                self.original_digests(msg).await?
            } else {
                crate::WireMessage::digests(msg, &encode).map_err(provider_error)?
            };
            live.push(Digest::from_bytes(*d.sent().as_bytes()));
        }
        assert_eq!(
            live.len(),
            messages.len(),
            "every live message has its sent digest"
        );
        Ok(live)
    }

    async fn original_digests(&self, message: &HistoryMessage) -> Result<MessageDigests> {
        let policy = self.policy.as_deref().ok_or_else(|| {
            NanocodeError::InvalidRequest(
                "a paged message needs its session's execution policy".into(),
            )
        })?;
        let orig = message
            .paged_original()
            .expect("a message that reaches the wire uncleared is paged");
        let loaded = match policy
            .load_records(vec![EncodedPayload::from_key(&orig)])
            .await
        {
            Ok(loaded) => loaded,
            Err(e) if missing_record(&e) => {
                let (_, cleared) = message
                    .paged_parts()
                    .expect("a paged message holds its cleared form");
                return Ok(MessageDigests::of(&cleared));
            }
            Err(e) => return Err(e.into()),
        };
        let [rec] = <[EncodedPayload; 1]>::try_from(loaded).map_err(|l| {
            durable::recovery_error(format!("loading a paged message returned {}", l.len()))
        })?;
        Ok(MessageDigests::of(rec.json().map_err(provider_error)?))
    }

    async fn splice_indexed(
        &self,
        turn: &str,
        facts: &ClaudeFacts,
        known: usize,
        messages: &[HistoryMessage],
    ) -> Result<()> {
        let live = self.sent_digests(messages).await?;
        let (folded, open) = facts
            .read(move |f| (f.digests_from(known), !f.unrendered().is_empty()))
            .await?;
        let (fl, ll) = (folded.len(), live.len());
        let lim = fl.min(ll);
        let mut prefix = 0;
        while prefix < lim && folded[prefix].as_ref() == Some(&live[prefix]) {
            prefix += 1;
        }
        let mut suffix = 0;
        while prefix + suffix < lim
            && folded[fl - 1 - suffix].as_ref() == Some(&live[ll - 1 - suffix])
        {
            suffix += 1;
        }
        if prefix == fl && !open {
            let msgs = self.typed_messages(&messages[prefix..]).await?;
            return append_facts(turn, facts, msgs, true).await;
        }
        let runs = changed_runs(&folded, &live, prefix, suffix);
        assert!(
            !runs.is_empty(),
            "a changed conversation splices at least once"
        );
        for (f_rng, l_rng) in runs {
            let d = D::Splice {
                from: conv_idx(known + f_rng.start)?,
                to: conv_idx(known + f_rng.end)?,
                messages: self.typed_messages(&messages[l_rng]).await?,
            };
            facts.decide(turn, d).await?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    pub(super) fn fact_model<'a>(
        &'a self,
        turn: &'a str,
        response: &'a MessageResponse,
        record: Option<&'a nanocode_durability_core::EncodedPayload>,
        replayed: bool,
        duration_ns: Option<u64>,
        attempt: Option<u32>,
        time_to_first_event_ns: Option<u64>,
        time_to_first_output_ns: Option<u64>,
    ) -> AgentFuture<'a, Result<()>> {
        Box::pin(async move {
            let Some(facts) = self.facts() else {
                return Ok(());
            };
            if replayed {
                let id = response.id.clone();
                if facts
                    .read(move |f| f.previous_message_id() == Some(id.as_str()))
                    .await?
                {
                    return Ok(());
                }
            }
            let (resp, content) = match record {
                Some(r) if facts.refers().await? => (
                    raw(&Referenced::of(response))?,
                    Some(content_ref(r).map_err(provider_error)?),
                ),
                _ => (raw(response)?, None),
            };
            let out = ModelOut {
                turn: turn.to_owned(),
                response: resp,
                content,
                duration_ns,
                attempt: attempt.map(|a| format!("{a}")),
                time_to_first_event_ns,
                time_to_first_output_ns,
                replayed,
            };
            facts.commit(Fact::ModelOut(out)).await?;
            if !replayed {
                let t = Decision::Time {
                    unix_millis: nanocode_platform::unix_millis(),
                };
                facts.commit(Fact::Decision(t)).await?;
            }
            Ok(())
        })
    }

    pub(super) async fn fact_route(&self, model: &str) -> Result<()> {
        match self.facts().filter(|f| f.facts_only()) {
            Some(f) => f
                .commit(Fact::Decision(Decision::Route {
                    model: model.into(),
                }))
                .await
                .map(drop),
            None => Ok(()),
        }
    }

    pub(super) async fn fact_compaction(
        &self,
        turn: &str,
        retained: usize,
        response: &MessageResponse,
    ) -> Result<()> {
        let Some(facts) = self.facts().filter(|f| !f.facts_only()) else {
            return Ok(());
        };
        let retained =
            u32::try_from(retained).map_err(|_| provider_error("a compaction outgrows u32"))?;
        facts.decide(turn, D::Compacting { retained }).await?;
        facts
            .commit(plain_model_out(turn, response)?)
            .await
            .map(drop)
    }

    pub(super) async fn fact_compacted(
        &self,
        turn: &str,
        response: &MessageResponse,
        replacement: &[HistoryMessage],
        (container, rapid, course): (Option<&str>, u8, ClaudeCourse),
    ) -> Result<()> {
        let Some(facts) = self.facts().filter(|f| f.facts_only()) else {
            return Ok(());
        };
        let tasks = self.standing_tasks()?;
        let mut lasting = facts.read(move |f| f.lasting(rapid, course, tasks)).await?;
        lasting.turn = (!turn.is_empty()).then(|| turn.to_owned());
        let d = D::Compacted {
            messages: self.typed_messages(replacement).await?,
            container: container.map(str::to_owned),
            lasting: Box::new(lasting),
        };
        facts.decide(turn, d).await?;
        facts.commit(plain_model_out(turn, response)?).await?;
        let wires = replacement.iter().map(HistoryMessage::wire).collect();
        facts.put_synced(None, wires).await
    }

    pub(super) async fn abandoned(&self, id: &str) -> Result<Option<ContentBlock>> {
        let Some(facts) = self.facts() else {
            return Ok(None);
        };
        if !call_open(facts, id).await? {
            return facts.read(result_of(id)).await;
        }
        let settled = match &self.abandon {
            Some(a) => a(id.to_owned())
                .await
                .map_err(durable::recovery_error)?
                .is_some(),
            None => false,
        };
        facts.refresh().await?;
        let res = facts.read(result_of(id)).await?;
        if settled && res.is_none() {
            return Err(durable::recovery_error(
                "a Claude call the runtime abandoned has no result in its fact log",
            ));
        }
        Ok(res)
    }

    pub(super) async fn unanswered_intent(&self, id: &str, tool: &str) -> Result<bool> {
        let Some(f) = self.facts().filter(|f| {
            !mutated(Mutation::FactsRedispatches)
                && f.facts_only()
                && (!f.reconciles()
                    || nanocode_gates::cells::replayed(tool)
                    || mutated(Mutation::FactsReconcileIgnored))
        }) else {
            return Ok(false);
        };
        call_open(f, id).await
    }

    pub(super) async fn settled_fact(&self, id: &str) -> Result<Option<ContentBlock>> {
        match self.facts() {
            Some(f) => f.read(result_of(id)).await,
            None => Ok(None),
        }
    }

    pub(super) async fn fact_intent(&self, turn: Option<&str>, id: &str, cell: bool) -> Result<()> {
        let Some(facts) = self.facts() else {
            return Ok(());
        };
        let key = id.to_owned();
        match facts
            .read(move |f| f.open_call(&key).map(|c| (c.intended, c.output)))
            .await?
        {
            Some((true, false)) if facts.facts_only() => Ok(()),
            Some((false, _)) => facts.intend(turn, id, cell).await,
            _ => Err(durable::recovery_error(
                "the Claude fact log holds no open call for a tool about to run",
            )),
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    pub(super) fn fact_result<'a>(
        &'a self,
        id: &'a str,
        content: &'a ToolResultContent,
        is_error: bool,
        metadata: Option<&'a Value>,
        tool_name: Option<&'a str>,
        tool_duration_ns: Option<u64>,
        tool_structured_result: Option<&'a Value>,
    ) -> AgentFuture<'a, Result<()>> {
        let st = if is_error { "failed" } else { "completed" };
        let meta = (
            is_error,
            metadata,
            st,
            tool_duration_ns,
            tool_structured_result,
        );
        Box::pin(self.commit_result(id, content, tool_name, meta))
    }

    pub(super) async fn fact_result_unknown(
        &self,
        id: &str,
        content: &ToolResultContent,
        tool_name: Option<&str>,
    ) -> Result<()> {
        self.commit_result(id, content, tool_name, (true, None, "unknown", None, None))
            .await
    }

    async fn commit_result(
        &self,
        id: &str,
        content: &ToolResultContent,
        tool: Option<&str>,
        meta: (bool, Option<&Value>, &str, Option<u64>, Option<&Value>),
    ) -> Result<()> {
        let (is_error, metadata, status, duration_ns, structured) = meta;
        let Some(facts) = self.facts() else {
            return Ok(());
        };
        if !call_open(facts, id).await? {
            return Ok(());
        }
        let output = tool_output_raw(content, is_error, metadata).map_err(provider_error)?;
        let structured_result = structured.map(|v| raw(v).map(Arc::from)).transpose()?;
        let res = EffectResult {
            call_id: id.to_owned(),
            output,
            duration_ns,
            status: Some(status.to_owned()),
            tool: tool.map(str::to_owned),
            structured_result,
        };
        facts.commit(Fact::EffectResult(res)).await.map(drop)
    }
}

pub(super) fn missing_record(error: &NanocodeError) -> bool {
    let first: Option<&(dyn std::error::Error + 'static)> = Some(error);
    std::iter::successors(first, |e| e.source()).any(|e| {
        matches!(
            e.downcast_ref::<DurabilityError>(),
            Some(DurabilityError::MissingPayload {
                part: PayloadPart::Record,
                ..
            })
        )
    })
}
