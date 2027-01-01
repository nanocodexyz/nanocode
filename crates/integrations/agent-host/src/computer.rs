#[cfg(not(target_family = "wasm"))]
mod imp {
    use std::sync::{Arc, OnceLock};

    type Shared = Vec<Arc<dyn nanocode_tool_contracts::Tool>>;

    pub(crate) struct Cua {
        tools: nanocode_sync::OnceCell<Option<Shared>>,
        unavailable: OnceLock<String>,
    }

    pub(crate) type Cell = Option<Arc<Cua>>;

    pub(crate) fn cell(explicit: Option<crate::ComputerTools>) -> Arc<Cua> {
        Arc::new(Cua {
            tools: match explicit {
                Some(c) => nanocode_sync::OnceCell::new_with(Some(Some(shared(&c)))),
                None => nanocode_sync::OnceCell::new(),
            },
            unavailable: OnceLock::new(),
        })
    }

    pub(crate) async fn connect(cell: Cell) -> Shared {
        let Some(cua) = cell else { return Vec::new() };
        cua.tools
            .get_or_init(|| async {
                selected(&cua)
                    .await
                    .map_err(|e| {
                        let _ = cua.unavailable.set(e.to_string());
                    })
                    .ok()
            })
            .await
            .clone()
            .unwrap_or_default()
    }

    #[cfg(not(feature = "cua"))]
    async fn selected(_: &Cua) -> Result<Shared, &'static str> {
        Err("computer use is not built in (nanocode without its `cua` feature)")
    }

    #[cfg(feature = "cua")]
    async fn selected(cua: &Cua) -> Result<Shared, nanocode_tool_contracts::ToolError> {
        use nanocode_trace::Instrument as _;
        let config = crate::ComputerConfig::detect()?;
        if let Some(missing) = config.unavailable() {
            let _ = cua.unavailable.set(missing);
        }
        let computer = crate::ComputerTools::connect(config)
            .instrument(nanocode_trace::info_span!("agent.host.computer.connect"))
            .await?;
        Ok(shared(&computer))
    }

    pub(crate) fn unavailable(cell: &Cell) -> Option<String> {
        cell.as_ref()?.unavailable.get().cloned()
    }

    fn shared(computer: &crate::ComputerTools) -> Shared {
        #[cfg(not(feature = "cua"))]
        match *computer {}
        #[cfg(feature = "cua")]
        computer
            .tools()
            .map(|tool| Arc::new(tool) as Arc<dyn nanocode_tool_contracts::Tool>)
            .collect()
    }
}

#[cfg(target_family = "wasm")]
mod imp {
    use std::sync::Arc;

    pub(crate) enum Computer {}
    pub(crate) type Cell = Option<Arc<Computer>>;

    pub(crate) async fn connect(cell: Cell) -> Vec<Arc<dyn nanocode_tool_contracts::Tool>> {
        cell.map_or_else(Vec::new, |c| match *c {})
    }

    pub(crate) fn unavailable(cell: &Cell) -> Option<String> {
        cell.as_ref().map(|c| match **c {})
    }
}

pub(super) use imp::*;
