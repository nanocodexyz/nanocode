mod admission;
mod execution;
mod registry;

pub use crate::embedded::OwnedToolContext;
pub use crate::selection::{
    DynamicToolProvider, ProviderGate, ToolExposure, ToolSource, Tools, ToolsBuildError,
    ToolsBuilder,
};
pub use execution::{ToolRuntime, ToolRuntimeControl};
pub use nanocode_tools::schema_for;
#[doc(hidden)]
pub use registry::RoutingCatalog;
pub(crate) use registry::ToolRegistry;

use std::{
    collections::{HashMap, HashSet},
    panic::AssertUnwindSafe,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use nanocode_code_mode::embedded::host_owned_name;
use nanocode_sync::FutureExt;
use nanocode_tools::{Tool, ToolContext, ToolDefinition, ToolInput, ToolOutput};
use nanocode_trace::{Instrument, info, info_span};
use serde_json::{Value, json, value::to_raw_value};

use crate::code_mode::{self, CodeModeExecution, CodeModeObserver};
