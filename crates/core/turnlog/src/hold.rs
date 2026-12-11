pub use nanocode_types_core::turn_types::{
    Answer, Answered, HeldCall, Hold, HoldError, Resumption,
};

pub(crate) fn prunable(hold: &Hold, retained: impl Fn(&str) -> bool) -> bool {
    let settled = matches!(hold, Hold::Settled { .. })
        || crate::sim::mutated(crate::sim::Mutation::HoldPrunesUnsettled);
    settled && hold.turn().is_some_and(|turn| !retained(turn))
}
