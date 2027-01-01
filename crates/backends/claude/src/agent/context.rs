use super::*;
use crate::session::Session;

pub(super) fn append_developer_notice<'a>(
    state: &'a State,
    text: String,
    prefix: Option<&'a str>,
) -> AgentFuture<'a, Result<Option<Snapshot>>> {
    let prefix = prefix.map(str::to_owned);
    Box::pin(async move {
        loop {
            let mut notified = std::pin::pin!(state.persistence_ready.notified());
            notified.as_mut().enable();
            let (shared, text, prefix) = (state.shared(), text.clone(), prefix.clone());
            let s = state.session();
            let fut = s.admit(move || Box::pin(admit(shared, text, prefix)));
            if let Some(snapshot) = fut.await?? {
                return Ok(snapshot);
            }
            notified.await;
        }
    })
}
async fn admit(
    state: Arc<State>,
    text: String,
    prefix: Option<String>,
) -> Result<Option<Option<Snapshot>>> {
    loop {
        let seen = state.session.get().map_or(0, Session::revision);
        if state.life.stopped() {
            return Err(NanocodeError::AgentStopped);
        }
        let mut snapshot = state.latest_boundary().await?;
        if let Some(p) = prefix.as_deref() {
            if latest_developer_notice(&snapshot, p).is_some_and(|l| l.ends_with(&text)) {
                return Ok(Some(None));
            }
            let ns = &mut snapshot.developer_notices;
            ns.retain(|(_, q)| !q.starts_with(p));
        }
        let notice = (nanocode_platform::uuid_v7().to_string(), text.clone());
        snapshot.developer_notices.push(notice.clone());
        let (owner, sup) = (Arc::clone(&state), prefix.clone());
        let job =
            move || Box::pin(persist(owner, snapshot, notice, sup)) as crate::session::Work<_>;
        if let Some(noticed) = state.session().persist_at(seen, job).await? {
            return noticed;
        }
    }
}
async fn persist(
    state: Arc<State>,
    snapshot: Snapshot,
    notice: (String, String),
    sup: Option<String>,
) -> Result<Option<Option<Snapshot>>> {
    if let Some(policy) = &state.policy {
        let op = state
            .steering()
            .call(|ts| {
                ts.iter()
                    .filter_map(|(k, t)| Some((k.0, t.operation.as_ref()?)))
                    .min_by_key(|x| x.0)
                    .map(|x| x.1.clone())
            })
            .await?;
        if let Some(op) = op {
            let step = format!("developer-notice-{}", notice.0);
            let (kind, val) = ("developer_notice".into(), json!(notice));
            let fut = policy.begin_step(op.clone(), step.clone(), kind, val);
            fut.await?;
            policy.complete_step(op, step, Value::Null).await?;
        } else {
            #[cfg(not(nanocode_gates_only))]
            if policy.journals_continuation() {
                use nanocode_agent_core::ExecutionPolicyDisposition::Retry;
                let val = serde_json::to_value(&snapshot).map_err(provider_error)?;
                if let Err(e) = policy.checkpoint(val).await {
                    if e.execution_policy_disposition() == Some(Retry) {
                        return Ok(None);
                    }
                    return Err(e);
                }
            }
        }
    }
    state.developer_notices.update(|q| {
        if let Some(p) = sup.as_deref() {
            q.retain(|(id, t)| id == &notice.0 || !t.starts_with(p));
        }
        if !q.iter().any(|(id, _)| id == &notice.0) {
            q.push(notice.clone());
        }
    });
    Ok(Some(Some(snapshot)))
}
