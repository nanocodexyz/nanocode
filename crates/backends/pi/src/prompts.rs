use nanocode_backend_pi_tools::{prompt_guidelines, prompt_snippet};

pub const PREAMBLE: &str = "You are a coding assistant running inside pi, a coding agent harness. Help users inspect files, run commands, and modify code.";
pub const ADDITIONAL_TOOLS_NOTE: &str = "Additional tools may be available.";
pub const DEFAULT_RESERVE_TOKENS: u64 = 16_384;
pub const DEFAULT_KEEP_RECENT_TOKENS: u64 = 20_000;
pub const SUMMARIZATION_SYSTEM_PROMPT: &str = "You are a context summarization assistant. Your task is to read a conversation between a user and an AI assistant, then produce a structured summary following the exact format specified.\n\nDo NOT continue the conversation. Do NOT respond to any questions in the conversation. ONLY output the structured summary.";
pub const SUMMARIZATION_PROMPT: &str = "The messages above are a conversation to summarize. Create a structured context checkpoint summary that another LLM will use to continue the work.\n\nUse this EXACT format:\n\n## Goal\n[What is the user trying to accomplish? Can be multiple items if the session covers separate tasks.]\n\n## Constraints & Preferences\n- [Any constraints, preferences, or requirements mentioned by user]\n- [Or \"(none)\" if none were mentioned]\n\n## Progress\n### Done\n- [x] [Completed tasks/changes]\n\n### In Progress\n- [ ] [Current work]\n\n### Blocked\n- [Issues preventing progress, if any]\n\n## Key Decisions\n- **[Decision]**: [Brief rationale]\n\n## Next Steps\n1. [Ordered list of what should happen next]\n\n## Critical Context\n- [Any data, examples, or references needed to continue]\n- [Or \"(none)\" if not applicable]\n\nKeep each section concise. Preserve exact file paths, function names, and error messages.";
pub const UPDATE_SUMMARIZATION_PROMPT: &str = "The messages above are NEW conversation messages to incorporate into the existing summary provided in <previous-summary> tags.\n\nUpdate the existing structured summary with new information. RULES:\n- PRESERVE all existing information from the previous summary\n- ADD new progress, decisions, and context from the new messages\n- UPDATE the Progress section: move items from \"In Progress\" to \"Done\" when completed\n- UPDATE \"Next Steps\" based on what was accomplished\n- PRESERVE exact file paths, function names, and error messages\n- If something is no longer relevant, you may remove it\n\nUse this EXACT format:\n\n## Goal\n[Preserve existing goals, add new ones if the task expanded]\n\n## Constraints & Preferences\n- [Preserve existing, add new ones discovered]\n\n## Progress\n### Done\n- [x] [Include previously done items AND newly completed items]\n\n### In Progress\n- [ ] [Current work - update based on progress]\n\n### Blocked\n- [Current blockers - remove if resolved]\n\n## Key Decisions\n- **[Decision]**: [Brief rationale] (preserve all previous, add new)\n\n## Next Steps\n1. [Update based on current state]\n\n## Critical Context\n- [Preserve important context, add new if needed]\n\nKeep each section concise. Preserve exact file paths, function names, and error messages.";
pub const TURN_PREFIX_SUMMARIZATION_PROMPT: &str = "The messages above are earlier context from an ongoing conversation. Later messages are stored separately and do not need to be reconstructed.\n\nCreate a concise checkpoint of the user's request and the progress shown above. This checkpoint will be placed before the later messages so the conversation can continue with the necessary context.\n\n## Original Request\n[What did the user ask for?]\n\n## Progress So Far\n- [Key decisions and work completed in these messages]\n\n## Context Needed to Continue\n- [Information from these messages needed to understand the later work]\n\nOnly summarize information explicitly present above. Do not infer or recreate later messages.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextFile {
    pub path: String,
    pub content: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtraToolPrompt {
    pub name: String,
    pub snippet: String,
    pub guidelines: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SystemPromptOptions {
    pub cwd: String,
    pub selected_tools: Vec<String>,
    pub extra_tools: Vec<ExtraToolPrompt>,
    pub append_system_prompt: Option<String>,
    pub context_files: Vec<ContextFile>,
    pub custom_prompt: Option<String>,
}

fn push_section(sections: &mut Vec<String>, tag: Option<&str>, content: &str) {
    let t = content.trim();
    if !t.is_empty() {
        sections.push(tag.map_or_else(|| t.to_owned(), |tag| format!("<{tag}>\n{t}\n</{tag}>")));
    }
}

pub fn build_system_prompt(opts: &SystemPromptOptions) -> String {
    let mut sections = Vec::new();
    if let Some(custom) = opts.custom_prompt.as_deref() {
        push_section(&mut sections, None, custom);
    } else {
        push_section(&mut sections, None, PREAMBLE);
        let selected: Vec<&str> = if opts.selected_tools.is_empty() {
            vec!["read", "bash", "edit", "write"]
        } else {
            opts.selected_tools.iter().map(String::as_str).collect()
        };
        let extra_for = |n: &str| opts.extra_tools.iter().find(|t| t.name == n);
        let tool_lines: Vec<String> = selected
            .iter()
            .filter_map(|&n| {
                prompt_snippet(n)
                    .or_else(|| extra_for(n).map(|e| e.snippet.as_str()))
                    .map(|s| format!("- {n}: {s}"))
            })
            .collect();
        let list = if tool_lines.is_empty() {
            "(none)".to_owned()
        } else {
            tool_lines.join("\n")
        };
        push_section(
            &mut sections,
            Some("tools"),
            &format!("{list}\n\n{ADDITIONAL_TOOLS_NOTE}"),
        );

        let mut rules = Vec::new();
        let mut add = |line: &str| {
            let t = line.trim();
            if !t.is_empty() && !rules.iter().any(|r| r == t) {
                rules.push(t.to_owned());
            }
        };
        if selected.contains(&"bash")
            && !["grep", "find", "ls"].iter().any(|t| selected.contains(t))
        {
            add("Use bash for file operations like ls, rg, find");
        }
        for &n in &selected {
            prompt_guidelines(n).iter().for_each(|g| add(g));
            if let Some(e) = extra_for(n) {
                e.guidelines.iter().for_each(|g| add(g));
            }
        }
        add("Be concise in your responses");
        add("Show file paths clearly when working with files");
        let body = rules
            .iter()
            .map(|l| format!("- {l}"))
            .collect::<Vec<_>>()
            .join("\n");
        push_section(&mut sections, Some("rules"), &body);
    }

    if let Some(append) = opts.append_system_prompt.as_deref() {
        push_section(&mut sections, Some("addendum"), append);
    }
    if !opts.context_files.is_empty() {
        let mut blocks = vec!["Project-specific instructions and guidelines:".to_owned()];
        for f in &opts.context_files {
            let t = f.content.trim();
            if !t.is_empty() {
                blocks.push(format!(
                    "<project_instructions path=\"{}\">\n{t}\n</project_instructions>",
                    f.path
                ));
            }
        }
        push_section(&mut sections, Some("project_context"), &blocks.join("\n\n"));
    }
    push_section(&mut sections, Some("cwd"), &opts.cwd.replace('\\', "/"));
    sections.join("\n\n")
}
