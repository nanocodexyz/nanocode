#![forbid(unsafe_code)]

mod commands;
mod fs;
mod memory;
mod model;
pub mod sim;

pub use commands::{ContextCommands, mount_commands};
pub use fs::{ContextFs, mount_fs};
pub use memory::ContextMemory;
pub use model::{
    CompactionRecord, ContextError, ContextSnapshot, IndexRange, Page, PageId, PageInput, PageKind,
    PageRef, Pin, PinEntry, PinScope,
};

pub fn mount<F, C>(
    files: F,
    commands: C,
    memory: ContextMemory,
) -> (ContextFs<F>, ContextCommands<C>) {
    (
        ContextFs::new(files, memory.clone()),
        ContextCommands::new(commands, memory),
    )
}
