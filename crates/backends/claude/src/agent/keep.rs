use super::*;
use crate::sim::{KeepTask, Mutation::HeadlessKeepaliveContinues, mutated};
use crate::{CacheTtl, FrozenWireProfile, Speed};
use Ordering::SeqCst;
use nanocode_agent_core::ClaudeModel;
use nanocode_trace::field::Empty;

pub(super) struct KeptRequest {
    pub(super) request: Arc<MessagesRequest>,
    pub(super) sent: Arc<WireScratch>,
    pub(super) wire_profile: Option<FrozenWireProfile>,
    pub(super) origin: Option<Arc<str>>,
    pub(super) reach: Duration,
}
impl State {
    pub(super) fn spent_aside(&self) -> Option<Usage> {
        let mut r = self.refreshed.update(Option::take);
        let s = SPENT_ASIDE.update(|m| m.remove(self.session_id.as_str()));
        if let (Some(total), Some(side)) = (&mut r, &s) {
            add_usage(total, side);
        }
        r.or(s)
    }
    pub(super) fn keep(&self, kept: KeptRequest) {
        if self.refresh_due(&kept).is_none() {
            self.kept.set(None);
            return;
        }
        self.kept.set(Some(Arc::new(kept)));
        self.refreshes.store(0, SeqCst);
        self.kept_changed.notify_waiters();
        if !self.keeping.swap(true, SeqCst) {
            match self.this.get() {
                Some(s) => spawn_task(Box::pin(keep_cache(
                    Weak::clone(s),
                    Arc::clone(&self.kept_changed),
                ))),
                None => self.keeping.store(false, SeqCst),
            }
        }
    }
    fn kept_wait(&self) -> Option<Duration> {
        let kept = Option::clone(&self.kept.get())?;
        self.refresh_due(&kept).or_else(|| {
            self.kept.update(|cur| {
                if cur.as_ref().is_some_and(|c| Arc::ptr_eq(c, &kept)) {
                    *cur = None;
                }
            });
            None
        })
    }
    pub(super) fn refresh_due(&self, kept: &KeptRequest) -> Option<Duration> {
        let req = &kept.request;
        let one_hour = req.cache_control.as_ref()?.ttl == Some(CacheTtl::OneHour);
        let root_or_fork = self.lineage.depth == 0
            || matches!(self.lineage.origin, Origin::Fork | Origin::SideConversation);
        let continues = (!self.headless || mutated(HeadlessKeepaliveContinues)) && root_or_fork;
        if !continues && !self.conversation.busy() {
            return None;
        }
        let model: ClaudeModel = req.model.parse().ok()?;
        let mut allowed = model.cache_refreshes(one_hour, req.speed == Some(Speed::Fast))?;
        if !continues {
            allowed = allowed.min(3);
        }
        let life = if one_hour {
            HOUR_CACHE_LIFETIME
        } else {
            CACHE_LIFETIME
        };
        let elapsed = nanocode_platform::elapsed(self.requested.read(|r| *r)?);
        let reach = kept.reach.saturating_mul(2);
        (self.refreshes.load(SeqCst) < allowed && elapsed < life)
            .then(|| life.saturating_sub(reach).saturating_sub(elapsed))
    }
    async fn refresh_kept(&self) {
        let Some(kept) = Option::clone(&self.kept.get())
            .filter(|k| self.refresh_due(k).is_some_and(|w| w.is_zero()))
        else {
            return;
        };
        let started = nanocode_platform::now();
        let span = nanocode_trace::info_span!(
            "claude.cache.refresh",
            session.id = self.session_id.as_str(),
            model = kept.request.model.as_str(),
            cached_input_tokens = Empty,
            cache_write_input_tokens = Empty,
            input_tokens = Empty,
        );
        let refreshed = async {
            let client = self.client.restore_wire_profile(kept.wire_profile.as_ref());
            let mut req = MessagesRequest::clone(&kept.request);
            req.max_tokens = 0;
            let inlined = images::inline_images(&self.images, &kept.sent).await?;
            let msgs = inlined.as_deref().unwrap_or(&kept.sent);
            let wire = client
                .prepare_cached_wire(&req, msgs, false, Some(&self.wire_cache))
                .map_err(provider_error)?;
            let origin = nanocode_http::layer::origin::Origin {
                context: kept.origin.clone(),
                session: Some(Arc::from(self.session_id.as_str())),
            };
            Ok::<_, NanocodeError>(
                origin
                    .scope(client.create_prepared(&wire))
                    .await
                    .map_err(provider_error)?
                    .usage,
            )
        }
        .instrument(span.clone())
        .await;
        let mut u = match refreshed {
            Ok(u) => u,
            Err(error) => {
                nanocode_trace::warn!(session_id = %self.session_id, %error, "a prompt cache refresh failed; refreshing stops until the next request");
                self.refreshes.store(u64::MAX, SeqCst);
                return;
            }
        };
        u.estimated_cost = self.estimate_cost(Some(&kept.request), &u);
        self.refreshed.update(|spent| match spent {
            Some(spent) => add_usage(spent, &u),
            None => *spent = Some(u.clone()),
        });
        let cw = u.cache_creation_input_tokens;
        span.record("cached_input_tokens", u.cache_read_input_tokens);
        span.record("cache_write_input_tokens", cw);
        span.record("input_tokens", u.input_tokens);
        if u.cache_read_input_tokens == 0 || cw > 0 {
            nanocode_trace::warn!(session_id = %self.session_id, read = u.cache_read_input_tokens, written = cw, "a prompt cache refresh arrived after the cache lapsed; refreshing stops until the next request");
            self.refreshes.store(u64::MAX, SeqCst);
            return;
        }
        self.requested.update(|r| {
            if r.is_none_or(|at| at < started) {
                *r = Some(started);
            }
        });
        self.requested_at
            .store(nanocode_platform::unix_millis() / 1000, SeqCst);
        self.refreshes.fetch_add(1, SeqCst);
    }
}
async fn keep_cache(state: Weak<State>, changed: Arc<Notify>) {
    let _counted = KeepTask::started();
    let active = || state.upgrade().filter(|s| !s.life.stopped());
    loop {
        let mut notified = std::pin::pin!(changed.notified());
        notified.as_mut().enable();
        let Some(s) = active() else { return };
        let Some(wait) = s.kept_wait() else {
            s.keeping.store(false, SeqCst);
            if s.kept_wait().is_some() && !s.keeping.swap(true, SeqCst) {
                continue;
            }
            return;
        };
        drop(s);
        nanocode_sync::select! {
            () = &mut notified => continue,
            () = sleep(wait) => {}
        }
        let Some(s) = active() else { return };
        s.refresh_kept().await;
    }
}
impl Drop for State {
    fn drop(&mut self) {
        self.kept_changed.notify_waiters();
    }
}
