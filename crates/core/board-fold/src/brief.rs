use std::fmt::Write;

use serde::{Deserialize, Serialize};

use crate::{
    Fold, Phase, Task, TaskId, ensure,
    sim::{Mutation, mutated},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BriefPolicy {
    pub tokens_max: u64,
    pub bytes_per_token: u64,
}

impl BriefPolicy {
    pub const fn tokens(&self, bytes: usize) -> u64 {
        (bytes as u64).div_ceil(self.bytes_per_token)
    }
    pub const fn bytes_max(&self) -> u64 {
        self.tokens_max.saturating_mul(self.bytes_per_token)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BriefError {
    UnknownTask,
    PolicyEmpty,
    OverBudget {
        tokens_required: u64,
        tokens_max: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Brief {
    pub task: TaskId,
    pub text: String,
    pub tokens: u64,
    pub steers: Vec<u64>,
    pub omitted_bytes: u64,
}

struct Draft {
    text: String,
    bytes_max: usize,
    omitted_bytes: u64,
}

fn omitted(bytes: usize) -> String {
    format!("\n[{bytes:020} bytes omitted]\n")
}

impl Draft {
    fn optional(&mut self, section: &str) {
        let remaining = self.bytes_max.saturating_sub(self.text.len());
        if section.len() <= remaining || mutated(Mutation::BriefOverBudget) {
            self.text.push_str(section);
            return;
        }
        let Some(mut cut) = remaining.checked_sub(omitted(section.len()).len()) else {
            self.omitted_bytes += section.len() as u64;
            return;
        };
        while !section.is_char_boundary(cut) {
            cut -= 1;
        }
        let dropped = section.len() - cut;
        self.text.push_str(&section[..cut]);
        self.text.push_str(&omitted(dropped));
        self.omitted_bytes += dropped as u64;
    }
}

fn outcome(task: &Task) -> Option<(&'static str, &str)> {
    match &task.phase {
        Phase::Done { result, .. } => Some(("done", result)),
        Phase::Failed { error, .. } => Some(("failed", error)),
        Phase::Cancelled { reason } => Some(("cancelled", reason)),
        _ => None,
    }
}

impl Fold {
    pub fn brief(&self, id: &TaskId, policy: &BriefPolicy) -> Result<Brief, BriefError> {
        ensure(
            policy.tokens_max > 0 && policy.bytes_per_token > 0,
            BriefError::PolicyEmpty,
        )?;
        let task = self.task(id).ok_or(BriefError::UnknownTask)?;
        let (text, steers) = self.required(id, task);
        let tokens_required = policy.tokens(text.len());
        ensure(
            tokens_required <= policy.tokens_max,
            BriefError::OverBudget {
                tokens_required,
                tokens_max: policy.tokens_max,
            },
        )?;
        let mut draft = Draft {
            text,
            bytes_max: usize::try_from(policy.bytes_max()).unwrap_or(usize::MAX),
            omitted_bytes: 0,
        };
        if let Some(parent) = task.spec.parent.as_ref().and_then(|p| self.task(p)) {
            draft.optional(&format!(
                "\n# Parent goal {}\n{}\n",
                parent.spec.id.0, parent.spec.spec
            ));
            if mutated(Mutation::BriefLeaksParentHistory) {
                for (by, body) in &parent.replies {
                    let _ = writeln!(draft.text, "{by}: {body}");
                }
            }
        }
        for prior in task.spec.needs.iter().chain(self.children(id)) {
            if let Some((kind, body)) = self.task(prior).and_then(outcome) {
                draft.optional(&format!("\n# Prior result {} ({kind})\n{body}\n", prior.0));
            }
        }
        let tokens = policy.tokens(draft.text.len());
        assert!(tokens <= policy.tokens_max, "brief over its token budget");
        Ok(Brief {
            task: id.clone(),
            text: draft.text,
            tokens,
            steers,
            omitted_bytes: draft.omitted_bytes,
        })
    }

    fn required(&self, id: &TaskId, task: &Task) -> (String, Vec<u64>) {
        let mut text = format!("# Task {}\n{}\n", id.0, task.spec.spec);
        if !task.spec.labels.is_empty() {
            text.push_str("\n# Labels\n");
            for (k, v) in &task.spec.labels {
                let _ = writeln!(text, "{k}={v}");
            }
        }
        if !task.spec.terms.is_default() {
            let _ = writeln!(text, "\n# Terms\n{:?}", task.spec.terms);
        }
        let pending: Vec<_> = self.steers(id).collect();
        let kept = pending
            .len()
            .saturating_sub(usize::from(mutated(Mutation::BriefDropsSteer)));
        let steers = pending[..kept]
            .iter()
            .map(|s| {
                let _ = writeln!(text, "\n# Steer {} from {}\n{}", s.seq, s.by, s.body);
                s.seq
            })
            .collect();
        (text, steers)
    }
}
