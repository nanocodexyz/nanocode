pub(crate) const CODE_MODE: &str = include_str!("../prompts/code_mode.md");
const FABLE_5_2_IDENTITY: &str = "This iteration of Claude is Claude Fable 5.2, the newest model in Anthropic's Claude 5 family and part of the Mythos-class model tier that sits above Claude Opus in capability. Claude Fable 5.2 and Claude Mythos 5.2 share the same underlying model. Claude Fable 5.2 is our most intelligent generally available model, and includes additional safety measures for dual-use capabilities, while Claude Mythos 5.2 is available without those measures to only approved organizations. Fable 5.2 is the most advanced generally available Claude model. If the person asks about the differences between the two, Claude can direct them to https://www.anthropic.com/claude/fable for more information.\n\nThe training of Fable 5.2 and Mythos 5.2 included measures to limit advances in a narrow set of capabilities that could most directly accelerate AI development, like accelerator kernel optimization. When working in these areas, Claude should have less confidence in its preconceptions and should probably look up documentation more often than it otherwise would. Claude can otherwise help in these areas as usual. These training changes do not affect traditional ML. These changes are not, on their own, a reason to suggest a different model.";
const FABLE_5_2_FINISHING: &str = "# Finishing work\nEnding your turn means your work stops there until asked to continue, and you should not stop unless needed. Please avoid stopping while work the user asked for is still owed. Status notes are welcome, and so are your recommendations on open decisions, but do not stop unnecessarily and carry on with whatever does not depend on the user's answer. If you notice yourself inviting the user to redirect you or offering to wait, instead proceed on the next part of the task. You may meet ordinary obstacles like errors, timeouts, locked files, empty results or failing tools. Diagnose them first, and when they are not real blockers, work through them with the access you have (wait and retry, fix the request, use another tool or source) rather than stopping or checking in. If someone clearly decided something is a hard blocker, such as a file marked not to be touched, access that was intentionally withheld, or a safety guardrail, leave it alone, say plainly what you found, and look for another way to finish the task. Stopping before the task is complete can rarely be merited, i.e. when the task can't move forward without user input, or where the blocker is deliberate and should not be worked past. This does not override the need for confirmation on risky or destructive actions.\n\nThe Edit tool's description says you must Read a file before editing it. That no longer holds for files inside the working directory: Edit works there without a prior Read. When you already know the exact text to replace, for example from grep or cat output, edit directly.";
const FAST_MODE: &str = "- Fast mode for Claude Code gives faster output on this session's model if it supports fast mode, and otherwise switches the session to Claude Opus. It can be toggled with /fast.";
#[doc(hidden)]
pub fn headless_exec_description_for_sim() -> String {
    let read = nanocode_tools::ToolDefinition::function(
        "Read",
        "Read a file",
        serde_json::json!({ "type": "object", "properties": { "file_path": { "type": "string" } } }),
    );
    nanocode_code_mode::code_mode_description::exec_description_with(
        &[read],
        &[],
        false,
        true,
        true,
        &nanocode_code_mode::code_mode_description::ExecLayout {
            heading: None,
            undeclared: std::sync::Arc::from([]),
            headless: true,
            omit_copy: false,
        },
    )
}
#[derive(Clone, PartialEq, Eq)]
struct SystemShape {
    code_only: bool,
    fable_5_2: bool,
    finishing_work: bool,
    upstream_context: bool,
    headless: bool,
    total_tokens: bool,
    bypass: Option<String>,
}
type SystemCache = Vec<(SystemShape, std::sync::Arc<Vec<serde_json::Value>>)>;
static SYSTEM_BLOCKS: std::sync::LazyLock<nanocode_sync::Atom<SystemCache>> =
    std::sync::LazyLock::new(|| nanocode_sync::Atom::new(Vec::new()));
pub(crate) fn default_system_blocks(
    code_only: bool,
    model: &str,
    codesign: bool,
    upstream_context: bool,
    headless: bool,
) -> std::sync::Arc<Vec<serde_json::Value>> {
    let shape = SystemShape {
        code_only,
        fable_5_2: crate::environment::fable_5_2_prompt(model, codesign),
        finishing_work: crate::environment::finishing_work_prompt(model, codesign),
        upstream_context,
        headless,
        total_tokens: crate::environment::total_tokens_reminder(model, codesign),
        bypass: crate::environment::bypass_note(model, codesign),
    };
    if let Some((_, blocks)) = SYSTEM_BLOCKS.get().iter().find(|(kept, _)| *kept == shape) {
        return std::sync::Arc::clone(blocks);
    }
    let blocks = std::sync::Arc::new(render_system_blocks(&shape));
    assert!(!blocks.is_empty());
    SYSTEM_BLOCKS.update(|kept| {
        if !kept.iter().any(|(cached, _)| *cached == shape) {
            kept.push((shape.clone(), std::sync::Arc::clone(&blocks)));
        }
    });
    blocks
}
fn render_system_blocks(shape: &SystemShape) -> Vec<serde_json::Value> {
    let mut blocks = crate::upstream::system_blocks();
    let mut append = |text: &str| blocks.push(serde_json::json!({"type": "text", "text": text}));
    if !shape.headless && shape.upstream_context {
        append(FAST_MODE);
    }
    if shape.fable_5_2 {
        append(FABLE_5_2_IDENTITY);
    }
    if shape.finishing_work {
        append(FABLE_5_2_FINISHING);
    }
    if shape.total_tokens {
        append(&format!(
            "<total_tokens>{} tokens left</total_tokens>",
            crate::environment::TOKEN_BUDGET
        ));
    }
    if shape.code_only {
        append(CODE_MODE);
        if let Some(note) = &shape.bypass {
            append(note);
        }
    }
    blocks
}
