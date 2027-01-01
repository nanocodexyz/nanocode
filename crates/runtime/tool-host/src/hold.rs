use std::{fmt, future::Future, sync::Arc};

use nanocode_tools::{Tool, ToolContext, ToolInput, ToolOutput, ToolResult};
pub use nanocode_types_core::turn_types::{Answer, Answered, Hold, HoldError, Resumption};
use serde_json::value::RawValue;

use crate::{embedded::HostFuture, wrap::LayeredTool};

pub struct HoldCall<'a> {
    pub call_id: &'a str,
    pub input: &'a RawValue,
    pub session_id: &'a str,
    pub tool: &'a str,
    pub turn_id: Option<&'a str>,
}

pub enum Judgment {
    Run,
    Refuse {
        message: String,
    },
    Hold {
        card: Box<RawValue>,
        key: String,
        message: String,
    },
}

pub trait HoldPolicy: Send + Sync + 'static {
    fn judge<'a>(&'a self, call: HoldCall<'a>) -> HostFuture<'a, Judgment>;
}

#[derive(Clone, Debug)]
pub enum LedgerError {
    Hold(HoldError),
    Journal(String),
}

impl fmt::Display for LedgerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hold(error) => error.fmt(formatter),
            Self::Journal(error) => write!(formatter, "the hold journal was not saved: {error}"),
        }
    }
}

impl std::error::Error for LedgerError {}

pub struct Running {
    pub input: Box<RawValue>,
    pub key: String,
}

pub trait HoldLedger: Send + Sync + 'static {
    fn hold<'a>(
        &'a self,
        key: &'a str,
        call: HoldCall<'a>,
        card: &'a RawValue,
    ) -> HostFuture<'a, Result<(), LedgerError>>;
    fn resolve<'a>(
        &'a self,
        key: &'a str,
        answer: Answer,
    ) -> HostFuture<'a, Result<Resumption, LedgerError>>;
    fn running<'a>(&'a self, call_id: &'a str) -> HostFuture<'a, Option<Running>>;
    fn claim<'a>(&'a self, key: &'a str) -> HostFuture<'a, bool>;
    fn release<'a>(&'a self, key: &'a str) -> HostFuture<'a, Result<(), LedgerError>>;
}

#[derive(Clone)]
pub struct Holds {
    ledger: Arc<dyn HoldLedger>,
    policy: Arc<dyn HoldPolicy>,
}

impl Holds {
    #[must_use]
    pub fn new(policy: Arc<dyn HoldPolicy>, ledger: Arc<dyn HoldLedger>) -> Self {
        Self { ledger, policy }
    }

    #[must_use]
    pub const fn ledger(&self) -> &Arc<dyn HoldLedger> {
        &self.ledger
    }

    #[must_use]
    #[cfg(not(target_family = "wasm"))]
    pub fn wrap_provider(
        &self,
        inner: Arc<dyn nanocode_tool_provider::DynamicToolProvider>,
    ) -> Arc<dyn nanocode_tool_provider::DynamicToolProvider> {
        crate::wrap::WrappedProvider::held(self.clone(), inner)
    }

    #[must_use]
    pub fn wrap(&self, inner: Arc<dyn Tool>) -> Arc<dyn Tool> {
        LayeredTool::holding(self.clone(), inner)
    }

    async fn admit(&self, name: &str, raw: &RawValue, context: &ToolContext<'_>) -> Admission {
        if let Some(Running {
            input: approved,
            key,
        }) = self.ledger.running(context.call_id()).await
        {
            if same_input(raw, &approved)
                || crate::sim::mutated(crate::sim::Mutation::ResumeIgnoresAnswer)
            {
                if self.ledger.claim(&key).await {
                    return Admission::Resume { key };
                }
                return Admission::Answer(ToolOutput::error(format!(
                    "tool `{name}` was not run: the call answered on hold `{key}` already ran or is running"
                )));
            }
            return Admission::Answer(ToolOutput::error(format!(
                "tool `{name}` was not run: its input differs from the input answered on hold `{key}`"
            )));
        }
        let call = || HoldCall {
            call_id: context.call_id(),
            input: raw,
            session_id: context.session_id(),
            tool: name,
            turn_id: context.turn_id(),
        };
        match self.policy.judge(call()).await {
            Judgment::Run => Admission::Run,
            Judgment::Refuse { message } => Admission::Answer(ToolOutput::error(message)),
            Judgment::Hold { card, key, message } => {
                Admission::Answer(match self.ledger.hold(&key, call(), &card).await {
                    Ok(()) => ToolOutput::text(message),
                    Err(error) => ToolOutput::error(format!(
                        "tool `{name}` was not run because its hold could not be recorded: {error}"
                    )),
                })
            }
        }
    }

    async fn run_judged<T, F>(
        &self,
        name: &str,
        raw: Result<Box<RawValue>, impl fmt::Display>,
        context: &ToolContext<'_>,
        answer: impl FnOnce(ToolOutput) -> T,
        run: impl FnOnce() -> F,
    ) -> T
    where
        F: Future<Output = T>,
    {
        let raw = match raw {
            Ok(raw) => raw,
            Err(error) => {
                return answer(ToolOutput::error(format!(
                    "tool `{name}` was not run: its input could not be read: {error}"
                )));
            }
        };
        match self.admit(name, &raw, context).await {
            Admission::Run => run().await,
            Admission::Resume { key } => {
                let output = run().await;
                if let Err(error) = self.ledger.release(&key).await {
                    nanocode_trace::warn!(%error, key, tool = %name, "a resumed held call ran but its release was not saved; it reads as uncertain until settled");
                }
                output
            }
            Admission::Answer(output) => answer(output),
        }
    }

    pub(crate) async fn execute_tool(
        &self,
        name: &str,
        inner: &Arc<dyn Tool>,
        input: ToolInput,
        context: ToolContext<'_>,
    ) -> ToolResult {
        let raw = raw_input(&input);
        self.run_judged(name, raw, &context, Ok, || inner.execute(input, context))
            .await
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) async fn execute_provider(
        &self,
        inner: &Arc<dyn nanocode_tool_provider::DynamicToolProvider>,
        name: &str,
        input: serde_json::Value,
        context: ToolContext<'_>,
    ) -> Option<ToolOutput> {
        let raw = serde_json::value::to_raw_value(&input);
        self.run_judged(name, raw, &context, Some, || {
            inner.execute(name, input, context)
        })
        .await
    }
}

pub fn raw_input(input: &ToolInput) -> Result<Box<RawValue>, String> {
    match input {
        ToolInput::Function(arguments) => Ok(arguments.clone()),
        ToolInput::SharedFunction(arguments) => Ok(arguments.to_raw()),
        ToolInput::Freeform(text) => {
            serde_json::value::to_raw_value(text).map_err(|error| error.to_string())
        }
    }
}

enum Admission {
    Run,
    Resume { key: String },
    Answer(ToolOutput),
}

fn same_input(given: &RawValue, approved: &RawValue) -> bool {
    given.get() == approved.get()
        || matches!(
            (
                serde_json::from_str::<serde_json::Value>(given.get()),
                serde_json::from_str::<serde_json::Value>(approved.get()),
            ),
            (Ok(given), Ok(approved)) if given == approved
        )
}
