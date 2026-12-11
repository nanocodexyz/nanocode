use crate::{
    ContextMemory, IndexRange, PageRef, PinScope,
    fs::{CMD_COMPACT, CMD_PIN, CMD_RESTORE, CMD_UNPIN},
};
use nanocode_shell::{Call, Commands, join, normalize};
use std::{future::Future, pin::Pin, rc::Rc};

const ALL_COMMANDS: [&[u8]; 4] = [CMD_COMPACT, CMD_RESTORE, CMD_PIN, CMD_UNPIN];

struct SharedCommands(Rc<dyn Commands>);

impl Commands for SharedCommands {
    fn has(&self, name: &[u8]) -> bool {
        self.0.has(name)
    }
    fn names(&self) -> Vec<Vec<u8>> {
        self.0.names()
    }
    fn run(&self, call: Call) -> Pin<Box<dyn Future<Output = i32>>> {
        self.0.run(call)
    }
}

pub fn mount_commands(inner: Rc<dyn Commands>, memory: ContextMemory) -> Rc<dyn Commands> {
    Rc::new(ContextCommands::new(SharedCommands(inner), memory))
}

pub struct ContextCommands<C> {
    inner: C,
    memory: ContextMemory,
}

impl<C> ContextCommands<C> {
    pub const fn new(inner: C, memory: ContextMemory) -> Self {
        Self { inner, memory }
    }

    pub const fn memory(&self) -> &ContextMemory {
        &self.memory
    }
}

fn is_context_command(name: &[u8]) -> bool {
    let normalized = normalize(name);
    ALL_COMMANDS.contains(&normalized.as_slice())
}

fn resolve_program(call: &Call) -> Vec<u8> {
    let raw = call.argv.first().map_or(&[][..], Vec::as_slice);
    if raw.starts_with(b"/") {
        normalize(raw)
    } else {
        normalize(&join(&call.cwd, raw))
    }
}

impl<C: Commands> Commands for ContextCommands<C> {
    fn has(&self, name: &[u8]) -> bool {
        is_context_command(name) || self.inner.has(name)
    }

    fn names(&self) -> Vec<Vec<u8>> {
        let mut names = self.inner.names();
        for cmd in ALL_COMMANDS {
            names.push(cmd.to_vec());
        }
        names
    }

    fn run(&self, call: Call) -> Pin<Box<dyn Future<Output = i32>>> {
        let program = resolve_program(&call);
        if !ALL_COMMANDS.contains(&program.as_slice()) {
            return self.inner.run(call);
        }
        let memory = self.memory.clone();
        Box::pin(async move { execute(memory, program, call).await })
    }
}

async fn execute(memory: ContextMemory, program: Vec<u8>, call: Call) -> i32 {
    let args = match decode_args(&call.argv) {
        Ok(args) => args,
        Err(message) => return fail(&call, &message).await,
    };
    let result = match program.as_slice() {
        CMD_PIN => run_pin(&memory, &args),
        CMD_UNPIN => run_unpin(&memory, &args),
        CMD_RESTORE => run_restore(&memory, &args),
        CMD_COMPACT => run_compact(&memory, &args, &call).await,
        _ => Err("unknown context command".to_owned()),
    };
    match result {
        Ok(line) => {
            let _ = call.stdout.write_all(format!("{line}\n").as_bytes()).await;
            0
        }
        Err(message) => fail(&call, &message).await,
    }
}

async fn fail(call: &Call, message: &str) -> i32 {
    let _ = call
        .stderr
        .write_all(format!("error: {message}\n").as_bytes())
        .await;
    1
}

fn decode_args(argv: &[Vec<u8>]) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(argv.len().saturating_sub(1));
    for arg in argv.iter().skip(1) {
        let text =
            std::str::from_utf8(arg).map_err(|_| "arguments must be valid UTF-8".to_owned())?;
        out.push(text.to_owned());
    }
    Ok(out)
}

fn run_pin(memory: &ContextMemory, args: &[String]) -> Result<String, String> {
    let mut target: Option<String> = None;
    let mut reason: Option<String> = None;
    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--object-id" | "--id" => {
                idx += 1;
                target = Some(
                    args.get(idx)
                        .ok_or("missing value for --object-id")?
                        .clone(),
                );
            }
            "--reason" => {
                idx += 1;
                reason = Some(args.get(idx).ok_or("missing value for --reason")?.clone());
            }
            value if !value.starts_with("--") && target.is_none() => {
                target = Some(value.to_owned());
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        idx += 1;
    }
    let target = target.ok_or("usage: /context/pin --object-id <idx|b3:...> [--reason <text>]")?;
    let selector = PageRef::parse(&target).map_err(|error| error.to_string())?;
    let id = memory
        .pin(
            &selector,
            PinScope::Agent,
            reason.unwrap_or_else(|| "agent pin".to_owned()),
        )
        .map_err(|error| error.to_string())?;
    Ok(format!("pinned {id}"))
}

fn run_unpin(memory: &ContextMemory, args: &[String]) -> Result<String, String> {
    let mut target: Option<String> = None;
    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--object-id" | "--id" => {
                idx += 1;
                target = Some(
                    args.get(idx)
                        .ok_or("missing value for --object-id")?
                        .clone(),
                );
            }
            value if !value.starts_with("--") && target.is_none() => {
                target = Some(value.to_owned());
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        idx += 1;
    }
    let target = target.ok_or("usage: /context/unpin --object-id <idx|b3:...>")?;
    let selector = PageRef::parse(&target).map_err(|error| error.to_string())?;
    let id = memory
        .unpin(&selector, PinScope::Agent)
        .map_err(|error| error.to_string())?;
    Ok(format!("unpinned {id}"))
}

fn run_restore(memory: &ContextMemory, args: &[String]) -> Result<String, String> {
    let mut target: Option<String> = None;
    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--object-id" | "--id" => {
                idx += 1;
                target = Some(
                    args.get(idx)
                        .ok_or("missing value for --object-id")?
                        .clone(),
                );
            }
            value if !value.starts_with("--") && target.is_none() => {
                target = Some(value.to_owned());
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        idx += 1;
    }
    let target = target.ok_or("usage: /context/restore --object-id <idx|b3:...>")?;
    let selector = PageRef::parse(&target).map_err(|error| error.to_string())?;
    let record = memory
        .restore(&selector)
        .map_err(|error| error.to_string())?;
    Ok(format!(
        "restored {} ({} pages)",
        record.summary_id,
        record.replaced_object_ids.len()
    ))
}

async fn run_compact(
    memory: &ContextMemory,
    args: &[String],
    call: &Call,
) -> Result<String, String> {
    let mut components: Option<String> = None;
    let mut summary: Option<String> = None;
    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--components" | "--range" => {
                idx += 1;
                components = Some(
                    args.get(idx)
                        .ok_or("missing value for --components")?
                        .clone(),
                );
            }
            "--summary" => {
                idx += 1;
                summary = Some(args.get(idx).ok_or("missing value for --summary")?.clone());
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        idx += 1;
    }
    let components =
        components.ok_or("usage: /context/compact --components <start..end> --summary <text|->")?;
    let summary_arg =
        summary.ok_or("usage: /context/compact --components <start..end> --summary <text|->")?;
    let summary_text = if summary_arg == "-" {
        let mut buf = Vec::new();
        call.stdin
            .read_to_end(&mut buf)
            .await
            .map_err(|error| error.to_string())?;
        String::from_utf8(buf).map_err(|_| "stdin summary must be UTF-8".to_owned())?
    } else {
        summary_arg
    };
    let range = IndexRange::parse(&components).map_err(|error| error.to_string())?;
    let record = memory
        .compact(range, summary_text)
        .map_err(|error| error.to_string())?;
    Ok(format!(
        "compacted {} pages ({} -> {} tok) into {}",
        record.replaced_object_ids.len(),
        record.est_tokens_before,
        record.est_tokens_after,
        record.summary_id
    ))
}
