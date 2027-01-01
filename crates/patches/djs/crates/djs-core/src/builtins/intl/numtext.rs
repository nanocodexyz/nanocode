use super::numdata;
use alloc::string::String;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct S(pub(super) u16);

impl S {
    pub(super) fn get(self) -> String {
        numdata::text(self.0)
    }

    pub(super) fn is_empty(self) -> bool {
        self.0 == 0
    }
}
