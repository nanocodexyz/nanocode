use super::{AgentDirectoryEntry, AgentSummary, MessageReceipt, Registry, SubagentControl};
use crate::{
    harness::{HarnessHandle, SideQuestionLease},
    model::{AgentId, MessagePriority, MessagePurpose},
    platform,
};
use nanocode_agent_core::{NanocodeError, SideAnswer, UsdAmount};
use std::{
    io::{Error, Result},
    num::NonZeroUsize,
    sync::Arc,
};

struct SideQuestion {
    lease: Option<SideQuestionLease>,
    registry: Arc<Registry>,
    root: String,
}

impl Drop for SideQuestion {
    fn drop(&mut self) {
        drop(self.lease.take());
        let reg = Arc::clone(&self.registry);
        let root = std::mem::take(&mut self.root);
        drop(platform::spawn(async move {
            reg.enforce_resident_limit(&root).await;
        }));
    }
}

impl SubagentControl {
    pub async fn send_user_message(
        &self,
        root: &str,
        id: AgentId,
        priority: MessagePriority,
        body: impl Into<String>,
    ) -> Result<MessageReceipt> {
        let body = body.into();
        Box::pin(async move {
            self.require_root(root).await?;
            self.registry.await_restored(root).await?;
            self.registry
                .deliver_message(
                    root,
                    None,
                    super::SendMessageTask::coordinate(id, priority, body),
                    true,
                    None,
                )
                .await
        })
        .await
    }

    pub async fn interrupt(&self, root: &str, id: AgentId) -> Result<Vec<AgentSummary>> {
        self.require_root(root).await?;
        self.registry.interrupt(root, id).await
    }

    pub async fn close(&self, root: &str, id: AgentId) -> Result<Vec<AgentSummary>> {
        self.require_root(root).await?;
        self.registry.close(root, id).await
    }

    pub async fn set_budget(
        &self,
        root: &str,
        id: AgentId,
        budget: Option<UsdAmount>,
    ) -> Result<AgentSummary> {
        self.require_root(root).await?;
        self.registry.await_restored(root).await?;
        self.registry.set_budget(root, id, budget).await
    }

    pub async fn budgets(&self, session_id: &str) -> Vec<(AgentId, UsdAmount)> {
        self.registry.budgets(session_id).await
    }

    pub async fn agents(&self, root: &str) -> Result<Vec<AgentDirectoryEntry>> {
        self.require_root(root).await?;
        self.registry.directory(root, true, false).await
    }

    pub async fn agents_page(
        &self,
        root: &str,
        after: Option<AgentId>,
        limit: NonZeroUsize,
    ) -> Result<(Vec<AgentDirectoryEntry>, Option<AgentId>)> {
        self.require_root(root).await?;
        self.registry
            .directory_page(root, true, false, None, after, Some(limit))
            .await
    }

    pub(super) async fn active(&self, root: &str) -> Result<Vec<AgentDirectoryEntry>> {
        self.require_root(root).await?;
        self.registry.await_restored(root).await?;
        self.registry
            .load_directory(root, super::DirectoryView::ResidentAndPending, false, None)
            .await
    }

    pub async fn session_id(&self, root: &str, id: AgentId) -> Result<String> {
        self.require_root(root).await?;
        self.registry.child_session_id(root, id).await
    }

    pub async fn side_question(
        &self,
        root: &str,
        id: AgentId,
        question: impl Into<String>,
    ) -> nanocode_agent_core::Result<SideAnswer> {
        let invalid = |error: Error| NanocodeError::InvalidRequest(error.to_string());
        let (harness, _guard) = self.lease_side_question(root, id).await.map_err(invalid)?;
        harness
            .agent()
            .await
            .map_err(invalid)?
            .side_question(question)
            .await
    }

    async fn lease_side_question(
        &self,
        root: &str,
        id: AgentId,
    ) -> Result<(HarnessHandle, SideQuestion)> {
        Box::pin(async move {
            self.require_root(root).await?;
            self.registry.await_restored(root).await?;
            let _target = self
                .registry
                .rehydrate(root, id, MessagePurpose::Coordinate)
                .await?;
            let scoped = root.to_owned();
            let (harness, lease) = self
                .registry
                .when_messages_flow(root, move |state| {
                    state.harness_in_scope(&scoped, id).map(|h| {
                        let lease = h.lease_side_question();
                        (h, lease)
                    })
                })
                .await??;
            Ok((
                harness,
                SideQuestion {
                    lease: Some(lease),
                    registry: Arc::clone(&self.registry),
                    root: root.to_owned(),
                },
            ))
        })
        .await
    }

    async fn require_root(&self, root: &str) -> Result<()> {
        if self.registry.is_root_session(root).await {
            Ok(())
        } else {
            Err(Error::other(format!(
                "{root} is not a root session with subagents"
            )))
        }
    }
}
