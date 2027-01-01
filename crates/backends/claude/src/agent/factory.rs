use super::*;
use crate::sim::{Mutation, mutated};
use Ordering::SeqCst;
use nanocode_agent_core::SessionInfo;

fn invalid(msg: &str) -> NanocodeError {
    NanocodeError::InvalidRequest(msg.into())
}
fn child_id(requested: Option<&str>) -> String {
    requested.map_or_else(|| nanocode_platform::uuid_v7().to_string(), str::to_owned)
}
fn copy_route(state: &State, recipe: &mut ClaudeBuilder) {
    recipe.effort = state.effort();
    recipe.thinking_mode = state.thinking_mode.get();
    recipe.fast_mode = state.fast_mode.load(SeqCst);
}
async fn finish_child(
    state: &State,
    mut recipe: ClaudeBuilder,
    host_context: Option<Arc<str>>,
) -> Result<(Agent, AgentEvents)> {
    state.initialize_child_workspace(&mut recipe)?;
    state.share_system_context(&mut recipe);
    Agent::persist_created(recipe.host_context(host_context).build()).await
}
pub(super) fn spawn(
    this: &ClaudeNativeFactory,
    parent: AgentHandle,
    options: SpawnOptions,
    host_context: Option<Arc<str>>,
) -> BackendFuture<Result<(Agent, AgentEvents)>> {
    let journal = parent.child_journal().is_some();
    let (state, recipe) = (this.owner(), this.recipe());
    Box::pin(async move {
        let state = state?;
        let native = state.model();
        let host_context = host_context.or_else(|| state.host_context.clone());
        let lineage =
            Lineage::child_of(&state.lineage, state.session_id.as_str(), Origin::Subagent);
        let id = child_id(options.session_id.as_deref());
        let mut recipe = match state.facts_child(recipe, &id, &lineage).await? {
            Ok(r) => r,
            Err(mut r) => {
                state.durable_child(&mut r, &id, &lineage, "spawn", journal)?;
                r
            }
        };
        recipe.session_id = Some(id);
        recipe.lineage = Some(lineage);
        let folded = recipe
            .folded_route
            .take()
            .filter(|_| !mutated(Mutation::FactsModelUnrestored));
        let (folded_model, folded_effort) =
            folded.map_or((None, None), |(m, e)| (Some(m), Some(e)));
        let fam_ok = options
            .selected_family()
            .is_none_or(|f| f == HarnessFamily::Claude);
        let thinking = if options.selected_harness_model().is_none() && fam_ok {
            recipe.claude.model = folded_model.unwrap_or(native);
            copy_route(&state, &mut recipe);
            options.selected_thinking()
        } else {
            let model = claude_selection(&native);
            let thinking = state.selected_thinking(&model);
            let options = options.resolve(model, thinking)?;
            let selected = options.selected_harness_model().expect("resolved model");
            if selected.family() != HarnessFamily::Claude {
                return Err(NanocodeError::UnsupportedCapability {
                    capability: "cross_family_spawn",
                });
            }
            recipe.claude.model = folded_model.unwrap_or_else(|| selected.as_str().into());
            let sys = recipe
                .model_systems
                .iter()
                .find(|(k, _)| k == &recipe.claude.model)
                .map(|(_, s)| s.to_string());
            if let Some(sys) = sys {
                recipe = recipe.system(sys);
            }
            recipe.fast_mode = state.fast_mode.load(SeqCst) && selected.supports_fast_mode();
            Some(options.selected_thinking().expect("resolved thinking"))
        };
        let mut recipe = recipe.subagent_defaults();
        if let Some(thinking) = thinking {
            recipe = recipe.thinking(thinking)?;
        }
        if let Some(effort) = folded_effort {
            recipe.effort = effort;
        }
        finish_child(&state, recipe, host_context).await
    })
}
pub(super) fn fork(
    this: &ClaudeNativeFactory,
    _parent: AgentHandle,
    request: ForkRequest,
) -> BackendFuture<Result<(Agent, AgentEvents)>> {
    let (state, mut recipe) = (this.owner(), this.recipe());
    Box::pin(async move {
        let state = state?;
        let requested = request.requested_session_id().map(str::to_owned);
        let (point, origin) = request.into_parts();
        if !matches!(origin, Origin::Fork | Origin::SideConversation) {
            return Err(invalid("a fork must be a fork or a side conversation"));
        }
        let mut snapshot = state.fork_point(point).await?;
        if !snapshot.has_conversation() {
            return Err(NanocodeError::ForkBeforeCompletedTurn);
        }
        let c = &mut snapshot.conversation;
        #[cfg(not(nanocode_gates_only))]
        {
            if let Some(seq) = c.compacted_pages.clone() {
                let err =
                    || invalid("a paged compacted history needs its parent's execution policy");
                let parent = state.policy.as_ref().ok_or_else(err)?;
                durable::prepend_compacted(c, parent.load_sequence(seq).await?)?;
            }
            if let Some(parent) = &state.policy {
                durable::unpage(c, parent.as_ref()).await?;
            }
            durable::materialize_code_calls(state.policy.as_deref(), c).await?;
        }
        snapshot.tasks = None;
        c.pending_continuation = false;
        c.previous_message_id = None;
        c.container = None;
        c.lifecycle_started = false;
        c.fallback_latch = FallbackLatch::Main;
        if origin == Origin::SideConversation {
            c.auto_compaction_suppressed = true;
        }
        recipe.claude.model = state.model();
        copy_route(&state, &mut recipe);
        let drop_cache = mutated(Mutation::ForkDropsOneHourCache);
        recipe.cache_one_hour = !drop_cache && state.cache_one_hour.load(SeqCst);
        recipe.cache_one_hour_explicit = drop_cache || state.cache_one_hour_explicit;
        let id = child_id(requested.as_deref());
        let lineage = Lineage::child_of(&state.lineage, state.session_id.as_str(), origin);
        snapshot.lineage = Some(lineage.clone());
        snapshot.conversation_id = Some(state.conversation_id.clone());
        let (mut recipe, folded) = match state.facts_fork(recipe, &id, &lineage).await? {
            Ok(folded) => (folded, true),
            Err(unfolded) => (unfolded, false),
        };
        if let Some(parent) = state.policy.as_ref().filter(|_| !folded) {
            let info = SessionInfo::new(id.clone(), HarnessFamily::Claude, lineage.clone());
            let policy = parent
                .branch(&info)?
                .ok_or(NanocodeError::ExecutionPolicyBranchUnsupported { operation: "fork" })?;
            if policy.state_id() != id {
                return Err(invalid(
                    "durable branch state ID must equal the child session ID",
                ));
            }
            policy
                .checkpoint(serde_json::to_value(&snapshot).map_err(provider_error)?)
                .await?;
            recipe.policy = Some(policy);
        }
        recipe.session_id = Some(id);
        recipe.lineage = Some(lineage);
        recipe.conversation_id = Some(state.conversation_id.clone());
        state.initialize_child_workspace(&mut recipe)?;
        state.share_system_context(&mut recipe);
        let policy = recipe.policy.clone();
        let facts = policy
            .as_ref()
            .and_then(|p| p.facts())
            .filter(|f| f.facts_only());
        let history = if facts.is_some() {
            Some(
                state
                    .typed_messages(&snapshot.conversation.packed_messages())
                    .await?,
            )
        } else {
            None
        };
        recipe.restored = Some(Box::new(snapshot));
        let child = Agent::persist_created(recipe.build()).await?;
        if let Some((facts, messages)) = facts.zip(history)
            && let Err(error) = facts.seed_fork(messages).await
        {
            child.0.abandon_created().await;
            return Err(error);
        }
        Ok(child)
    })
}
pub(super) fn restore(
    this: &ClaudeNativeFactory,
    parent: AgentHandle,
    checkpoint: SessionCheckpoint,
    host_context: Option<Arc<str>>,
) -> BackendFuture<Result<(Agent, AgentEvents)>> {
    let journal = parent.child_journal().is_some();
    let (avail, recipe) = (this.owner(), this.recipe());
    Box::pin(async move {
        let state = avail?;
        let mut recipe = recipe.resume(checkpoint)?;
        if recipe
            .lineage
            .as_ref()
            .is_none_or(|l| l.origin == Origin::Subagent)
        {
            recipe = recipe.subagent_defaults();
        }
        if let Some(kept) = recipe.restored.as_mut().and_then(|r| r.context.as_mut()) {
            state.lend_instructions(kept);
        }
        if let (Some(id), Some(lineage)) = (recipe.session_id.clone(), recipe.lineage.clone()) {
            state.durable_child(&mut recipe, &id, &lineage, "restore", journal)?;
        }
        finish_child(&state, recipe, host_context).await
    })
}
