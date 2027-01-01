use serde_json::{Value, json};

pub const NAMES: [&str; 4] = ["read", "bash", "edit", "write"];

pub const READ_DESCRIPTION: &str = "Read the contents of a file. Supports text files and images (jpg, png, gif, webp, bmp). Images are sent as attachments. For text files, output is truncated to 2000 lines or 50KB (whichever is hit first). Use offset/limit for large files. When you need the full file, continue with offset until complete.";
pub const BASH_DESCRIPTION: &str = "Execute a bash command in the current working directory. Returns stdout and stderr. Output is truncated to last 2000 lines or 50KB (whichever is hit first). If truncated, full output is saved to a temp file. Optionally provide a timeout in seconds.";
pub const EDIT_DESCRIPTION: &str = "Edit a single file using exact text replacement. Every edits[].oldText must match a unique, non-overlapping region of the original file. If two changes affect the same block or nearby lines, merge them into one edit instead of emitting overlapping edits. Do not include large unchanged regions just to connect distant changes.";
pub const WRITE_DESCRIPTION: &str = "Write content to a file. Creates the file if it doesn't exist, overwrites if it does. Automatically creates parent directories.";

pub fn description(name: &str) -> Option<&'static str> {
    match name {
        "read" => Some(READ_DESCRIPTION),
        "bash" => Some(BASH_DESCRIPTION),
        "edit" => Some(EDIT_DESCRIPTION),
        "write" => Some(WRITE_DESCRIPTION),
        _ => None,
    }
}

fn p(ty: &str, desc: &str) -> Value {
    json!({ "type": ty, "description": desc })
}

fn obj(props: Value, req: &[&str]) -> Value {
    json!({ "type": "object", "properties": props, "required": req })
}

pub fn parameters(name: &str) -> Option<Value> {
    Some(match name {
        "read" => obj(
            json!({
                "path": p("string", "Path to the file to read (relative or absolute)"),
                "offset": p("number", "Line number to start reading from (1-indexed)"),
                "limit": p("number", "Maximum number of lines to read"),
            }),
            &["path"],
        ),
        "bash" => obj(
            json!({
                "command": p("string", "Shell command to execute"),
                "timeout": p("number", "Timeout in seconds (optional, no default timeout)"),
            }),
            &["command"],
        ),
        "edit" => obj(
            json!({
                "path": p("string", "Path to the file to edit (relative or absolute)"),
                "edits": {
                    "type": "array",
                    "description": "One or more targeted replacements. Each edit is matched against the original file, not incrementally. Do not include overlapping or nested edits. If two changes touch the same block or nearby lines, merge them into one edit instead.",
                    "items": obj(
                        json!({
                            "oldText": p("string", "Exact text for one targeted replacement. It must be unique in the original file and must not overlap with any other edits[].oldText in the same call."),
                            "newText": p("string", "Replacement text for this targeted edit."),
                        }),
                        &["oldText", "newText"],
                    ),
                },
            }),
            &["path", "edits"],
        ),
        "write" => obj(
            json!({
                "path": p("string", "Path to the file to write (relative or absolute)"),
                "content": p("string", "Content to write to the file"),
            }),
            &["path", "content"],
        ),
        _ => return None,
    })
}

pub fn prompt_snippet(name: &str) -> Option<&'static str> {
    match name {
        "read" => Some("Read file contents"),
        "bash" => Some("Execute bash commands (ls, grep, find, etc.)"),
        "edit" => Some(
            "Make precise file edits with exact text replacement, including multiple disjoint edits in one call",
        ),
        "write" => Some("Create or overwrite files"),
        _ => None,
    }
}

pub fn prompt_guidelines(name: &str) -> &'static [&'static str] {
    match name {
        "read" => &["Use read to examine files instead of cat or sed."],
        "bash" => {
            &["You can inspect PI_* environment variables for current model and session details."]
        }
        "edit" => &[
            "Use edit for targeted changes. Batch changes to one file in a single call.",
            "Each edits[].oldText must exactly and uniquely match the original file. Keep matches short and non-overlapping; merge nearby changes without including large unchanged regions.",
        ],
        "write" => &["Use write only for new files or complete rewrites."],
        _ => &[],
    }
}
