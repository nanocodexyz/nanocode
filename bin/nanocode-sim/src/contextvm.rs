use std::{
    cell::Cell, future::Future, ops::Range, pin::Pin, process::ExitCode, rc::Rc, sync::Arc,
    time::Duration,
};

use nanocode_bytes::Bytes;
use nanocode_context_vm::{
    ContextMemory, ContextSnapshot, PageInput, PageKind, PageRef, PinScope,
    sim::{self as vm_sim, Mutation as Rule},
};
use nanocode_shell::{Ended, HostInfo, Identity, Limits, Machine, MemFs, NoCommands};
use nanocode_sync::block_on;
use nanocode_workspace::{Command, Config, Workspace};
use serde_json::json;

use crate::rng::{FNV_OFFSET, Rng, fnv};

const SLICE: u32 = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextVmMutation {
    None,
    AllowCompactPinned,
    AllowSplitToolPair,
    AllowBuriedRestore,
    EvictPinnedOnFallback,
    DropCompactedObjects,
    AllowUnpinHarness,
}

impl ContextVmMutation {
    const ALL: [Self; 7] = [
        Self::None,
        Self::AllowCompactPinned,
        Self::AllowSplitToolPair,
        Self::AllowBuriedRestore,
        Self::EvictPinnedOnFallback,
        Self::DropCompactedObjects,
        Self::AllowUnpinHarness,
    ];

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|mutation| mutation.name() == name)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::AllowCompactPinned => "allow_compact_pinned",
            Self::AllowSplitToolPair => "allow_split_tool_pair",
            Self::AllowBuriedRestore => "allow_buried_restore",
            Self::EvictPinnedOnFallback => "evict_pinned_on_fallback",
            Self::DropCompactedObjects => "drop_compacted_objects",
            Self::AllowUnpinHarness => "allow_unpin_harness",
        }
    }

    pub fn names() -> String {
        Self::ALL
            .into_iter()
            .filter(|mutation| *mutation != Self::None)
            .map(Self::name)
            .collect::<Vec<_>>()
            .join(", ")
    }

    const fn rule(self) -> Rule {
        match self {
            Self::None => Rule::None,
            Self::AllowCompactPinned => Rule::AllowCompactPinned,
            Self::AllowSplitToolPair => Rule::AllowSplitToolPair,
            Self::AllowBuriedRestore => Rule::AllowBuriedRestore,
            Self::EvictPinnedOnFallback => Rule::EvictPinnedOnFallback,
            Self::DropCompactedObjects => Rule::DropCompactedObjects,
            Self::AllowUnpinHarness => Rule::AllowUnpinHarness,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ContextVmStats {
    pub shell_runs: u64,
    pub compactions: u64,
    pub restores: u64,
    pub evictions: u64,
}

impl ContextVmStats {
    pub fn add(&mut self, other: &Self) {
        self.shell_runs += other.shell_runs;
        self.compactions += other.compactions;
        self.restores += other.restores;
        self.evictions += other.evictions;
    }
}

struct ContextVmOutcome {
    digest: u64,
    wrong: Option<String>,
    stats: ContextVmStats,
    shape: String,
}

struct FakeMachine {
    tick: Cell<u64>,
}

impl Machine for FakeMachine {
    fn now(&self) -> Duration {
        let current = self.tick.get();
        self.tick.set(current + 1);
        Duration::from_secs(1_700_000_000 + current)
    }

    fn sleep(&self, _duration: Duration) -> Pin<Box<dyn Future<Output = ()>>> {
        Box::pin(std::future::ready(()))
    }

    fn random(&self, bytes: &mut [u8]) {
        for (idx, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::try_from(idx & 0xff).unwrap_or(0);
        }
    }
}

fn build_workspace(memory: ContextMemory) -> Result<Workspace, String> {
    let config = Config {
        files: Arc::new(|| Rc::new(MemFs::new(Rc::new(FakeMachine { tick: Cell::new(0) })))),
        machine: Arc::new(|| Rc::new(FakeMachine { tick: Cell::new(0) })),
        fetch: None,
        credentials: None,
        identity: Identity {
            info: HostInfo::default(),
            pid: 100,
            user: b"agent".to_vec(),
            group: b"agent".to_vec(),
            home: b"/".to_vec(),
        },
        limits: Limits {
            fuel: 1_000_000,
            output: 1024 * 1024,
            file: 1024 * 1024,
            operations: 100_000,
            depth: 32,
            memory: 16 * 1024 * 1024,
        },
        commands: Arc::new(|| Rc::new(NoCommands)),
        env: Vec::new(),
        without: Vec::new(),
        strict: false,
        git: false,
        slice: SLICE,
    }
    .with_context_vm(memory);
    Workspace::start(config).map_err(|error| format!("start workspace: {error}"))
}

async fn run_sh(
    workspace: &Workspace,
    script: &str,
    stats: &mut ContextVmStats,
) -> Result<(i32, String, String), String> {
    stats.shell_runs += 1;
    let finished = workspace
        .run(Command {
            script: script.to_owned(),
            cwd: b"/".to_vec(),
            env: Vec::new(),
            stdin: None,
            timeout: None,
        })
        .await?;
    let stdout = String::from_utf8_lossy(&finished.ran.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&finished.ran.stderr).into_owned();
    let code = match finished.ran.ended {
        Ended::Exited(code) => code,
        other => return Err(format!("script did not exit normally: {other:?}")),
    };
    Ok((code, stdout, stderr))
}

fn seed_pages(memory: &ContextMemory, seed: u64) -> Result<(String, String), String> {
    let mut rng = Rng::derive(seed, "context_vm");
    memory
        .append(
            PageInput::new(
                PageKind::SystemPrompt,
                json!({ "role": "system", "content": format!("system-{seed}") }),
            )
            .with_est_tokens(400)
            .with_pin(PinScope::Harness, "system instructions"),
        )
        .map_err(|error| error.to_string())?;
    memory
        .append(
            PageInput::new(
                PageKind::ToolDescriptorSet,
                json!({ "tools": ["bash", "read", "edit"] }),
            )
            .with_est_tokens(120)
            .with_pin(PinScope::Harness, "tool descriptors"),
        )
        .map_err(|error| error.to_string())?;
    memory
        .append(
            PageInput::new(
                PageKind::UserMessage,
                json!({ "role": "user", "content": format!("fix quote bug seed={seed}") }),
            )
            .with_est_tokens(40)
            .with_pin(PinScope::Harness, "current user request"),
        )
        .map_err(|error| error.to_string())?;
    let call_1 = format!("call_a_{}", rng.below(1000));
    let call_2 = format!("call_b_{}", rng.below(1000));
    let call_3 = format!("call_c_{}", rng.below(1000));
    memory
        .append(
            PageInput::new(
                PageKind::AssistantMessage,
                json!({ "role": "assistant", "content": "[tool_calls: bash]" }),
            )
            .with_est_tokens(45)
            .with_tool_call_ids(vec![call_1.clone()]),
        )
        .map_err(|error| error.to_string())?;
    memory
        .append(
            PageInput::new(
                PageKind::ToolResult,
                json!({ "message": { "content": format!("grep parser.rs ok seed={seed}") } }),
            )
            .with_est_tokens(1800)
            .with_tool_result_for(call_1),
        )
        .map_err(|error| error.to_string())?;
    memory
        .append(
            PageInput::new(
                PageKind::AssistantMessage,
                json!({ "role": "assistant", "content": "[tool_calls: bash]" }),
            )
            .with_est_tokens(40)
            .with_tool_call_ids(vec![call_2.clone()]),
        )
        .map_err(|error| error.to_string())?;
    let test_result_id = memory
        .append(
            PageInput::new(
                PageKind::ToolResult,
                json!({ "message": { "content": format!("FAILED: lexer::escaped_quote seed={seed}") } }),
            )
            .with_est_tokens(2400)
            .with_tool_result_for(call_2),
        )
        .map_err(|error| error.to_string())?;
    memory
        .append(
            PageInput::new(
                PageKind::AssistantMessage,
                json!({ "role": "assistant", "content": "[tool_calls: read]" }),
            )
            .with_est_tokens(35)
            .with_tool_call_ids(vec![call_3.clone()]),
        )
        .map_err(|error| error.to_string())?;
    let lexer_id = memory
        .append(
            PageInput::new(
                PageKind::ToolResult,
                json!({ "message": { "content": "fn lex_string() {}" } }),
            )
            .with_est_tokens(200)
            .with_tool_result_for(call_3),
        )
        .map_err(|error| error.to_string())?;
    memory
        .spill_output(
            "test.log".to_owned(),
            Bytes::from(format!("ok 1\nFAILED: quote_escape seed={seed}\nok 2\n")),
        )
        .map_err(|error| error.to_string())?;
    Ok((test_result_id.to_string(), lexer_id.to_string()))
}

fn simulate(seed: u64, mutation: ContextVmMutation) -> ContextVmOutcome {
    vm_sim::mutate(mutation.rule());
    let mut stats = ContextVmStats::default();
    let mut digest = FNV_OFFSET;
    let shape = format!("seed={seed}");
    let wrong = block_on(async {
        let memory = ContextMemory::new();
        let (test_result_id, lexer_id) = seed_pages(&memory, seed)?;
        let workspace = build_workspace(memory.clone())?;

        let (code, ls_root, _) = run_sh(&workspace, "ls /", &mut stats).await?;
        if code != 0 || !ls_root.lines().any(|line| line.trim() == "context") {
            return Err(format!("expected /context in root listing, got code={code} out={ls_root:?}"));
        }
        digest = fnv(digest, ls_root.as_bytes());

        let (code, status_out, _) = run_sh(&workspace, "cat /context/status", &mut stats).await?;
        if code != 0 || !status_out.contains("est_tokens: 5080") {
            return Err(format!("unexpected /context/status: code={code} out={status_out:?}"));
        }

        let (code, _, _) = run_sh(&workspace, "/context/unpin --object-id 0", &mut stats).await?;
        if code == 0 {
            return Err("agent was allowed to unpin harness-pinned page 0".to_owned());
        }

        let (code, pin_out, pin_err) = run_sh(
            &workspace,
            "/context/pin --object-id 8 --reason 'lexer.rs for edit'",
            &mut stats,
        )
        .await?;
        if code != 0 || !pin_out.contains(&lexer_id) {
            return Err(format!("pin index 8 failed: code={code} out={pin_out:?} err={pin_err:?}"));
        }

        let (code, _, _) = run_sh(
            &workspace,
            "/context/compact --components 7..8 --summary 'should fail pinned'",
            &mut stats,
        )
        .await?;
        if code == 0 {
            return Err("compaction was allowed to compact agent-pinned page 8".to_owned());
        }

        let (code, _, _) = run_sh(
            &workspace,
            "/context/compact --components 3..5 --summary 'should fail split pair'",
            &mut stats,
        )
        .await?;
        if code == 0 {
            return Err("compaction was allowed to split tool call pair at 5..6".to_owned());
        }

        let (code, cmp1_out, cmp1_err) = run_sh(
            &workspace,
            "/context/compact --components 3..6 --summary 'Ruled out parser.rs; lexer.rs fails on quotes'",
            &mut stats,
        )
        .await?;
        if code != 0 {
            return Err(format!("valid compaction failed: code={code} err={cmp1_err:?}"));
        }
        stats.compactions += 1;
        digest = fnv(digest, cmp1_out.as_bytes());

        let snap1: ContextSnapshot = {
            let (code, json_out, json_err) =
                run_sh(&workspace, "cat /context/current.json", &mut stats).await?;
            if code != 0 {
                return Err(format!("cat /context/current.json failed: {json_err}"));
            }
            serde_json::from_str(&json_out)
                .map_err(|error| format!("parse /context/current.json: {error}"))?
        };
        if snap1.pages.len() != 6 || snap1.compactions.len() != 1 {
            return Err(format!(
                "expected 6 active pages and 1 compaction, got {} and {}",
                snap1.pages.len(),
                snap1.compactions.len()
            ));
        }
        let inner_summary_id = snap1.compactions[0].summary_id.to_string();

        let (code, paged_out, paged_err) = run_sh(
            &workspace,
            &format!("grep 'FAILED:' /context/objects/{test_result_id}"),
            &mut stats,
        )
        .await?;
        if code != 0 || !paged_out.contains("lexer::escaped_quote") {
            return Err(format!(
                "demand page-in from /context/objects failed: code={code} out={paged_out:?} err={paged_err:?}"
            ));
        }

        let (code, spill_out, spill_err) =
            run_sh(&workspace, "grep 'FAILED:' /context/outputs/test.log", &mut stats).await?;
        if code != 0 || !spill_out.contains("quote_escape") {
            return Err(format!(
                "spilled output grep failed: code={code} out={spill_out:?} err={spill_err:?}"
            ));
        }

        let (code, _, unpin_err) =
            run_sh(&workspace, "/context/unpin --object-id 5", &mut stats).await?;
        if code != 0 {
            return Err(format!("unpin agent pin failed: {unpin_err}"));
        }

        let (code, cmp2_out, cmp2_err) = run_sh(
            &workspace,
            "printf '%s' 'outer summary folding inner' | /context/compact --components 3..5 --summary -",
            &mut stats,
        )
        .await?;
        if code != 0 {
            return Err(format!("chained stdin compaction failed: code={code} err={cmp2_err:?}"));
        }
        stats.compactions += 1;
        digest = fnv(digest, cmp2_out.as_bytes());

        let snap2 = memory.snapshot();
        let outer_summary_id = snap2
            .compactions
            .last()
            .ok_or_else(|| "missing outer compaction record".to_owned())?
            .summary_id
            .to_string();

        let (code, _, _) = run_sh(
            &workspace,
            &format!("/context/restore --object-id {inner_summary_id}"),
            &mut stats,
        )
        .await?;
        if code == 0 {
            return Err("buried inner compaction was restored out from under outer compaction".to_owned());
        }

        let (code, _, rest_err) = run_sh(
            &workspace,
            &format!("/context/restore --object-id {outer_summary_id}"),
            &mut stats,
        )
        .await?;
        if code != 0 {
            return Err(format!("restore outer compaction failed: {rest_err}"));
        }
        stats.restores += 1;

        let (code, _, ctl_err) = run_sh(
            &workspace,
            &format!("printf 'restore %s\n' '{inner_summary_id}' > /context/ctl"),
            &mut stats,
        )
        .await?;
        if code != 0 {
            return Err(format!("ctl restore inner compaction failed: {ctl_err}"));
        }
        stats.restores += 1;

        let snap_restored = memory.snapshot();
        if snap_restored.pages.len() != 9 || snap_restored.est_tokens != 5080 {
            return Err(format!(
                "restored state mismatch: len={} tok={}",
                snap_restored.pages.len(),
                snap_restored.est_tokens
            ));
        }

        memory
            .pin(
                &PageRef::Index(8),
                PinScope::Agent,
                "protect from fallback eviction".to_owned(),
            )
            .map_err(|error| error.to_string())?;
        let evicted = memory.evict_to_budget(600);
        stats.evictions += u64::try_from(evicted.len()).unwrap_or(0);
        let snap_after_evict = memory.snapshot();
        let active_ids: Vec<String> = snap_after_evict
            .pages
            .iter()
            .map(|page| page.object_id.to_string())
            .collect();
        if !active_ids.contains(&lexer_id) {
            return Err("fallback eviction dropped agent-pinned lexer page".to_owned());
        }
        if snap_after_evict.pages.len() < 4 {
            return Err(format!(
                "fallback eviction dropped harness-pinned pages: remaining={}",
                snap_after_evict.pages.len()
            ));
        }
        digest = fnv(digest, &snap_after_evict.est_tokens.to_le_bytes());
        Ok(())
    })
    .err();
    vm_sim::mutate(Rule::None);
    ContextVmOutcome {
        digest,
        wrong,
        stats,
        shape,
    }
}

fn run_seed(seed: u64, mutation: ContextVmMutation) -> ContextVmOutcome {
    std::panic::catch_unwind(|| simulate(seed, mutation)).unwrap_or_else(|panic| {
        vm_sim::mutate(Rule::None);
        let message = panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned()))
            .unwrap_or_default();
        ContextVmOutcome {
            digest: 0,
            wrong: Some(format!("panic: {message}")),
            stats: ContextVmStats::default(),
            shape: String::new(),
        }
    })
}

pub fn judge(
    seed: u64,
    mutation: ContextVmMutation,
    twice: bool,
    verbose: bool,
    totals: &mut ContextVmStats,
) -> Option<String> {
    let first = run_seed(seed, mutation);
    totals.add(&first.stats);
    if verbose {
        println!(
            "seed {seed} digest {:016x} {} stats={:?}",
            first.digest, first.shape, first.stats
        );
    }
    if first.wrong.is_some() || !twice {
        return first
            .wrong
            .map(|message| format!("{} :: {message}", first.shape));
    }
    let second = run_seed(seed, mutation);
    (second.digest != first.digest || second.wrong.is_some()).then(|| {
        format!(
            "{} :: nondeterminism: digest {:016x} then {:016x}",
            first.shape, first.digest, second.digest
        )
    })
}

pub fn replay(seed: u64, mutation: ContextVmMutation) -> String {
    let mut command = format!("nanocode-sim --scenario context_vm --seed {seed}");
    if mutation != ContextVmMutation::None {
        command.push_str(" --mutation ");
        command.push_str(mutation.name());
    }
    command
}

pub fn report(
    seeds: &Range<u64>,
    passed: u64,
    failed: u64,
    twice: bool,
    mutation: ContextVmMutation,
    totals: &ContextVmStats,
) -> ExitCode {
    println!(
        "RESULT seeds={}..{} scenario=context_vm mutation={} passed={passed} failed={failed} twice={twice} stats={totals:?}",
        seeds.start,
        seeds.end,
        mutation.name()
    );
    match mutation {
        ContextVmMutation::None if failed == 0 => ExitCode::SUCCESS,
        ContextVmMutation::None => ExitCode::FAILURE,
        _ if failed > 0 => {
            println!("MUTATION {} caught by {failed} seeds", mutation.name());
            ExitCode::SUCCESS
        }
        _ => {
            println!("MUTATION {} NOT caught", mutation.name());
            ExitCode::FAILURE
        }
    }
}
