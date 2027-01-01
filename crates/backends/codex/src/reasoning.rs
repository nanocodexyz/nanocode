use crate::client::{
    Model, Thinking,
    responses::{ResponseHistory, ResponseItem},
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct ReasoningState {
    pin: ReasoningPin,
    latest_override: Option<AuthoredOverride>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
struct AuthoredOverride {
    history_index: usize,
    effort: Thinking,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum ReasoningPin {
    #[default]
    Unset,
    Compacted,
    Active {
        model: String,
        effort: Thinking,
    },
}

impl ReasoningState {
    fn validate_item(
        &self,
        item_at: impl FnOnce(usize) -> Option<ResponseItem>,
    ) -> crate::Result<()> {
        let invalid = |detail: &str| crate::NanocodeError::InvalidCheckpoint(detail.to_owned());
        let ReasoningPin::Active { model, effort } = &self.pin else {
            return if self.latest_override.is_none() {
                Ok(())
            } else {
                Err(invalid("reasoning override has no active baseline"))
            };
        };
        let model = model
            .parse::<Model>()
            .map_err(|_| invalid("reasoning baseline model is unsupported"))?;
        if !model.supports_reasoning_effort_updates() || !model.supports_thinking(*effort) {
            return Err(invalid("reasoning baseline effort is unsupported"));
        }
        if let Some(authored) = &self.latest_override
            && (!model.supports_thinking(authored.effort)
                || !matches!(item_at(authored.history_index),
                    Some(ResponseItem::ConfigurationUpdate { reasoning })
                        if reasoning.effort == model.wire_thinking(authored.effort)))
        {
            return Err(invalid(
                "authored reasoning override does not match retained history",
            ));
        }
        Ok(())
    }

    pub(crate) fn validate(&self, history: &[ResponseItem]) -> crate::Result<()> {
        self.validate_item(|index| history.get(index).cloned())
    }

    pub(crate) fn validate_history(&self, history: &ResponseHistory) -> crate::Result<()> {
        self.validate_item(|index| history.get(index).cloned())
    }

    pub(crate) fn reconcile_history_repair<'a, 'b>(
        &mut self,
        before: impl Iterator<Item = &'a ResponseItem>,
        after: impl Iterator<Item = &'b ResponseItem>,
    ) {
        let Some(authored) = &mut self.latest_override else {
            return;
        };
        let is_update =
            |item: &&ResponseItem| matches!(item, ResponseItem::ConfigurationUpdate { .. });
        let ordinal = before
            .take(authored.history_index)
            .filter(is_update)
            .count();
        if let Some((index, _)) = after
            .enumerate()
            .filter(|(_, item)| is_update(item))
            .nth(ordinal)
        {
            authored.history_index = index;
        }
    }

    fn active_effort(&self, model: Model) -> Option<Thinking> {
        match &self.pin {
            ReasoningPin::Active {
                model: pinned,
                effort,
            } if pinned == model.as_str() => Some(*effort),
            _ => None,
        }
    }

    pub(crate) fn request_effort(
        &self,
        model: Model,
        selected: Thinking,
        supported: bool,
    ) -> Thinking {
        supported
            .then(|| self.active_effort(model))
            .flatten()
            .unwrap_or(selected)
    }

    pub(crate) fn effective_effort(
        &self,
        model: Model,
        selected: Thinking,
        supported: bool,
    ) -> Thinking {
        if supported && let Some(effort) = self.active_effort(model) {
            return self
                .latest_override
                .as_ref()
                .map_or(effort, |authored| authored.effort);
        }
        selected
    }

    pub(crate) fn pin(&mut self, model: Model, selected: Thinking, supported: bool) -> Thinking {
        if !supported {
            *self = Self::default();
            return selected;
        }
        if let Some(effort) = self.active_effort(model) {
            return effort;
        }
        self.pin = ReasoningPin::Active {
            model: model.as_str().to_owned(),
            effort: selected,
        };
        self.latest_override = None;
        selected
    }

    pub(crate) fn sampling_update(
        &mut self,
        model: Model,
        selected: Thinking,
        supported: bool,
        history_len: usize,
    ) -> Option<ResponseItem> {
        if !supported {
            *self = Self::default();
            return None;
        }
        if matches!(self.pin, ReasoningPin::Unset | ReasoningPin::Compacted) {
            self.pin(model, selected, supported);
            return None;
        }
        let established = self.active_effort(model).map(|effort| {
            self.latest_override
                .as_ref()
                .map_or(effort, |authored| authored.effort)
        });
        self.pin(model, selected, supported);
        if established == Some(selected) {
            return None;
        }
        self.latest_override = Some(AuthoredOverride {
            history_index: history_len,
            effort: selected,
        });
        Some(ResponseItem::configuration_update(
            model.wire_thinking(selected),
        ))
    }

    pub(crate) fn compacted(&mut self) {
        self.pin = ReasoningPin::Compacted;
        self.latest_override = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampling_update_pins_unset_without_emitting_configuration_update() {
        let mut state = ReasoningState::default();
        assert!(
            state
                .sampling_update(Model::Sol62, Thinking::High, true, 0)
                .is_none()
        );
        assert_eq!(
            state.request_effort(Model::Sol62, Thinking::High, true),
            Thinking::High
        );
        assert_eq!(
            state.effective_effort(Model::Sol62, Thinking::High, true),
            Thinking::High
        );
    }

    #[test]
    fn sampling_update_emits_only_when_active_effort_changes() {
        let mut state = ReasoningState::default();
        assert!(
            state
                .sampling_update(Model::Sol62, Thinking::High, true, 0)
                .is_none()
        );
        assert!(
            state
                .sampling_update(Model::Sol62, Thinking::High, true, 2)
                .is_none()
        );
        let update = state
            .sampling_update(Model::Sol62, Thinking::Max, true, 4)
            .expect("effort change after active baseline emits configuration_update");
        assert!(matches!(update, ResponseItem::ConfigurationUpdate { .. }));
        assert_eq!(
            state.request_effort(Model::Sol62, Thinking::Max, true),
            Thinking::High
        );
        assert_eq!(
            state.effective_effort(Model::Sol62, Thinking::Max, true),
            Thinking::Max
        );
        assert!(
            state
                .sampling_update(Model::Sol62, Thinking::Max, true, 5)
                .is_none()
        );
    }

    #[test]
    fn sampling_update_repins_compacted_without_emitting_configuration_update() {
        let mut state = ReasoningState::default();
        assert!(
            state
                .sampling_update(Model::Sol62, Thinking::High, true, 0)
                .is_none()
        );
        state.compacted();
        assert!(
            state
                .sampling_update(Model::Sol62, Thinking::Medium, true, 2)
                .is_none()
        );
        assert_eq!(
            state.request_effort(Model::Sol62, Thinking::Medium, true),
            Thinking::Medium
        );
        assert_eq!(
            state.effective_effort(Model::Sol62, Thinking::Medium, true),
            Thinking::Medium
        );
    }
}
