use crate::sim::{Mutation, mutated};
use std::path::Path;

use nanocode_backend_antigravity_client::Content;

pub const SYSTEM: &str = include_str!("../prompts/system.md");
pub const SKILLS: &str = include_str!("../prompts/skills.md");
pub const SEARCH: &str = include_str!("../prompts/search_web.md");
const LOGS: &str = "<appDataDir>/brain/<conversation-id>/.system_generated/logs";
pub const COMPACTION: &str = include_str!("../prompts/compaction.md");

const CONTEXT_DRIFT_HEAD: &str = "Updated session context (preserving cached system prefix):\n";
const CONTEXT_DRIFT_EMPTY: &str =
    "Session context updated; preserving original cached system prefix.";
const CONTEXT_RESTORED: &str = concat!(
    "Session context restored to the original cached system instructions. ",
    "Follow those instructions instead of earlier session context updates.",
);
const REQUEST_HEAD: &str = "<USER_REQUEST>\n";
const REQUEST_TIME: &str = "\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: ";
const REQUEST_TAIL: &str = ".\n</ADDITIONAL_METADATA>";
const SETTINGS_HEAD: &str =
    "\n<USER_SETTINGS_CHANGE>\nThe user changed setting `Model Selection` from None to ";
const SETTINGS_TAIL: &str = ". No need to comment on this change if the user doesn't ask about it. If reporting what model you are, please use a human readable name instead of the exact string.\n</USER_SETTINGS_CHANGE>";

pub struct Environment<'a> {
    pub os: &'a str,
    pub workspace: &'a Path,
    pub skills: &'a [(String, String, String)],
}

pub fn system(environment: &Environment<'_>) -> String {
    let skills = if environment.skills.is_empty() {
        String::new()
    } else {
        SKILLS.replace(
            "{{skill_list}}",
            &environment
                .skills
                .iter()
                .map(|(name, path, description)| format!("- {name} ({path}): {description}"))
                .collect::<Vec<_>>()
                .join("\n"),
        )
    };
    let cwd = environment.workspace.display().to_string();
    SYSTEM
        .replace("{{skills}}", &skills)
        .replace("{{os}}", environment.os)
        .replace("{{workspaces}}", &format!("- {cwd}"))
        .replace("{{cwd}}", &cwd)
}

pub fn session_information(app_data: &Path, conversation: &str) -> String {
    let artifacts = app_data.join("brain").join(conversation);
    format!(
        "<session_information>\nApp Data Directory: {}\nConversation ID: {conversation}\nArtifact Directory Path: {}\n</session_information>",
        app_data.display(),
        artifacts.display()
    )
}

#[cfg(not(target_family = "wasm"))]
pub(crate) fn user_rules(global: Option<&str>, project: Option<&str>) -> Option<String> {
    fn non_empty(text: Option<&str>) -> Option<&str> {
        text.map(str::trim_end)
            .filter(|text| !text.trim().is_empty())
    }
    let global = non_empty(global);
    let project = non_empty(project)
        .filter(|text| mutated(Mutation::UserRulesDedupeDropped) || global != Some(*text));
    if global.is_none() && project.is_none() {
        return None;
    }
    let mut out = String::from(
        "<user_rules>\nThe following are user-defined rules that you MUST ALWAYS FOLLOW WITHOUT ANY EXCEPTION.\n",
    );
    if let Some(text) = global {
        out.push_str(&format!(
            "<RULE[user_global]>\n{text}\n</RULE[user_global]>\n"
        ));
    }
    if let Some(text) = project {
        out.push_str(&format!("<RULE[workspace]>\n{text}\n</RULE[workspace]>\n"));
    }
    out.push_str("</user_rules>");
    Some(out)
}

pub(crate) fn template_drift_notice(pinned: &str, live: &str) -> String {
    let common = pinned
        .lines()
        .zip(live.lines())
        .take_while(|(a, b)| a == b)
        .count();
    let delta = live.lines().skip(common).collect::<Vec<_>>().join("\n");
    match delta.trim() {
        "" => CONTEXT_DRIFT_EMPTY.to_owned(),
        trimmed => format!("{CONTEXT_DRIFT_HEAD}{trimmed}"),
    }
}

pub(crate) fn template_restore_notice(rules: Option<&str>, extra: Option<&str>) -> String {
    let mut notice = CONTEXT_RESTORED.to_owned();
    for text in rules.into_iter().chain(extra) {
        notice.push('\n');
        notice.push_str(text);
    }
    notice
}

pub(crate) fn should_send_template_notice(contents: &[Content], notice: &str) -> bool {
    let latest = contents
        .iter()
        .rev()
        .filter(|content| {
            content.role == "user"
                && content
                    .parts
                    .first()
                    .and_then(|part| part.text.as_deref())
                    .is_some_and(|text| text.starts_with(REQUEST_HEAD))
        })
        .flat_map(|content| content.parts.iter().skip(1).rev())
        .find_map(|part| {
            let (_, body) = part.text.as_deref()?.split_once("\n\n<SYSTEM_MESSAGE>\n")?;
            let text = body.strip_suffix("\n</SYSTEM_MESSAGE>")?;
            (text == CONTEXT_DRIFT_EMPTY
                || text.starts_with(CONTEXT_DRIFT_HEAD)
                || text.starts_with(CONTEXT_RESTORED))
            .then_some(text)
        });
    match latest {
        Some(previous) => previous != notice || mutated(Mutation::ReopenRepeatsContext),
        None => !notice.starts_with(CONTEXT_RESTORED),
    }
}

pub fn user_request(text: &str, local_time: &str, settings_change: Option<&str>) -> String {
    let mut out = format!("{REQUEST_HEAD}{text}{REQUEST_TIME}{local_time}{REQUEST_TAIL}");
    if let Some(model) = settings_change {
        out.push_str(SETTINGS_HEAD);
        out.push_str(model);
        out.push_str(SETTINGS_TAIL);
    }
    out
}

pub(crate) fn request_parts(text: &str, rendered: &str) -> Option<(String, Option<String>)> {
    let rest = rendered
        .strip_prefix(REQUEST_HEAD)?
        .strip_prefix(text)?
        .strip_prefix(REQUEST_TIME)?;
    let (time, tail) = rest.split_once(REQUEST_TAIL)?;
    let settings = if tail.is_empty() {
        None
    } else {
        Some(
            tail.strip_prefix(SETTINGS_HEAD)?
                .strip_suffix(SETTINGS_TAIL)?
                .to_owned(),
        )
    };
    let parts = (time.to_owned(), settings);
    (user_request(text, &parts.0, parts.1.as_deref()) == rendered).then_some(parts)
}

pub fn context_summary(generated: &str, requests: &[String], summary: &str, logs: bool) -> String {
    let requests = requests
        .iter()
        .enumerate()
        .map(|(index, request)| format!("{}. {request}", index + 1))
        .collect::<Vec<_>>()
        .join("\n");
    let mut out = format!(
        "<CONTEXT_SUMMARY>\nThe following is a summary of the conversation history that has been truncated to fit within the context window:\n\nThis summary was generated at {generated}.\n\n# User Requests\nThe following were the most recent user requests in chronological order:\n{requests}\n\n# Previous Session Summary:\n{summary}\n"
    );
    if logs {
        out.push_str(&format!(
            "\n# Conversation Logs\nStart with the compact transcript; if a step has `truncated_fields`, read only that specific line in `transcript_full.jsonl`:\n- `{LOGS}/transcript.jsonl`\n- `{LOGS}/transcript_full.jsonl`\n"
        ));
    }
    out.push_str("</CONTEXT_SUMMARY>");
    out
}
