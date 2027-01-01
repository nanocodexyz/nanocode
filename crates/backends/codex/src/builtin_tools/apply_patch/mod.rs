use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fmt::Write as _,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use nanocode_process_contracts::FileHost;
use nanocode_tools::{ToolCallFuture, ToolDefinition};
use serde_json::json;

use super::{StandardTool, Tool, ToolContext, ToolInput, ToolOutput, ToolResult};

mod parser;

use parser::{Hunk, UpdateFileChunk, normalize_path, parse_patch, seek_sequence, seek_whitespace};

static LENIENT_MATCHING: AtomicBool = AtomicBool::new(false);

pub fn set_lenient_matching(enabled: bool) {
    LENIENT_MATCHING.store(enabled, Ordering::Relaxed);
}

fn lenient(context: ToolContext<'_>) -> bool {
    context.tool_settings().lenient_patches || LENIENT_MATCHING.load(Ordering::Relaxed)
}

pub(crate) struct ApplyPatchHandler {
    workspace: PathBuf,
    patches: Patches,
}

impl ApplyPatchHandler {
    #[cfg(not(target_family = "wasm"))]
    pub(crate) const fn local(workspace: PathBuf) -> Self {
        Self {
            workspace,
            patches: Patches::Local,
        }
    }

    pub(crate) const fn host(workspace: PathBuf, files: Arc<dyn FileHost>) -> Self {
        Self {
            workspace,
            patches: Patches::Host(files),
        }
    }
}

impl Tool for ApplyPatchHandler {
    fn definition(&self) -> ToolDefinition {
        StandardTool::ApplyPatch.definition()
    }

    fn execute<'a, 'b, 'c>(
        &'a self,
        input: ToolInput,
        context: ToolContext<'b>,
    ) -> ToolCallFuture<'c, ToolResult>
    where
        'a: 'c,
        'b: 'c,
        Self: 'c,
    {
        Box::pin(async move {
            let patch = match input {
                ToolInput::Freeform(text) => text,
                ToolInput::Function(_) | ToolInput::SharedFunction(_) => {
                    input.decode_json::<FunctionPatch>()?.input
                }
            };
            Ok(
                match self
                    .patches
                    .apply(patch, self.workspace.clone(), context)
                    .await
                {
                    Ok(out) => ToolOutput::text(out).with_structured_result(json!({})),
                    Err(err) => ToolOutput::error(err),
                },
            )
        })
    }
}

#[derive(serde::Deserialize)]
struct FunctionPatch {
    #[serde(alias = "patch")]
    input: String,
}

pub(crate) enum Patches {
    Host(Arc<dyn FileHost>),
    #[cfg(not(target_family = "wasm"))]
    Local,
}

impl Patches {
    pub(crate) async fn apply(
        &self,
        patch: String,
        directory: PathBuf,
        context: ToolContext<'_>,
    ) -> Result<String, String> {
        let lenient = lenient(context);
        match self {
            Self::Host(files) => apply_host(&patch, &directory, files.as_ref(), lenient)
                .await
                .map_err(|e| format!("apply_patch verification failed: {e}")),
            #[cfg(not(target_family = "wasm"))]
            Self::Local => {
                match nanocode_platform::spawn_blocking(move || {
                    apply_in(&patch, &directory, lenient)
                })
                .await
                {
                    Ok(Ok(out)) => Ok(out),
                    Ok(Err(e)) => Err(format!("apply_patch verification failed: {e}")),
                    Err(e) => Err(format!("apply_patch task failed: {e}")),
                }
            }
        }
    }
}

async fn apply_host(
    patch: &str,
    workspace: &Path,
    files: &dyn FileHost,
    lenient: bool,
) -> Result<String, String> {
    let (hunks, required) = prepare_hunks(patch, workspace)?;
    let mut initial = HashMap::new();
    for path in required {
        let src = resolve(workspace, &path);
        let contents = files
            .read(&src)
            .await
            .and_then(|c| c.ok_or_else(|| "No such file or directory".into()))
            .map_err(|e| format!("Failed to read file to update {}: {e}", src.display()))?;
        initial.insert(path, contents);
    }
    let plan = plan_hunks(hunks, &initial, lenient, |p| {
        normalize_path(&resolve(workspace, p))
    })?;
    for op in plan.operations() {
        match op {
            PatchOperation::Write { path, contents } => {
                let t = resolve(workspace, path);
                files
                    .write(&t, contents)
                    .await
                    .map_err(|e| format!("Failed to write file {}: {e}", t.display()))?;
            }
            PatchOperation::Delete { path } => {
                let t = resolve(workspace, path);
                files
                    .remove(&t)
                    .await
                    .map_err(|e| format!("Failed to delete file {}: {e}", t.display()))?;
            }
        }
    }
    Ok(plan.summary().to_owned())
}

pub(crate) fn heredoc(script: &str) -> Result<Option<(String, Option<String>, String)>, String> {
    let Some((patch, dir, rest, quoted)) = parse_heredoc(script) else {
        return Ok(None);
    };
    if !quoted && patch.contains(['$', '\x60', '\\']) {
        return Err("apply_patch heredoc may require shell expansion; quote the delimiter or use the apply_patch tool with the intended literal patch".to_owned());
    }
    Ok(Some((patch, dir, rest)))
}

fn parse_heredoc(script: &str) -> Option<(String, Option<String>, String, bool)> {
    let script = script.trim_start();
    let (dir, inv) = match script
        .strip_prefix("cd")
        .and_then(|s| s.strip_prefix([' ', '\t']))
        .map(|s| s.trim_start_matches([' ', '\t']))
        .and_then(|arg| {
            let (d, rest) = match arg.chars().next()? {
                '\'' => arg[1..].split_once('\'')?,
                '"' => {
                    let pair = arg[1..].split_once('"')?;
                    (!pair.0.contains(['$', '\x60', '\\'])).then_some(pair)?
                }
                _ => arg.split_at(
                    arg.find(|c: char| c.is_whitespace() || "'\"&|;<>()$\\\x60".contains(c))
                        .unwrap_or(arg.len()),
                ),
            };
            let rest = rest
                .trim_start_matches([' ', '\t'])
                .strip_prefix("&&")?
                .trim_start_matches([' ', '\t']);
            (!d.is_empty()).then(|| (d.to_owned(), rest))
        }) {
        Some((d, rest)) => (Some(d), rest),
        None => (None, script),
    };
    let redir = ["apply_patch", "applypatch"]
        .iter()
        .find_map(|n| inv.strip_prefix(n))?
        .trim_start_matches([' ', '\t'])
        .strip_prefix("<<")?
        .trim_start_matches([' ', '\t']);
    let (strip_tabs, redir) = match redir.strip_prefix('-') {
        Some(r) => (true, r.trim_start_matches([' ', '\t'])),
        None => (false, redir),
    };
    let (header, body) = redir.split_once('\n')?;
    let trimmed = header.trim_end_matches([' ', '\t']);
    let delim = match trimmed.chars().next()? {
        q @ ('\'' | '"') => trimmed.strip_prefix(q)?.strip_suffix(q)?,
        _ => trimmed,
    };
    if delim.is_empty() || delim.contains(|c: char| c.is_whitespace() || "'\"&|;<>()".contains(c)) {
        return None;
    }
    let mut lines = body.split('\n');
    let mut patch = Vec::new();
    loop {
        let line = lines.next()?;
        let cand = if strip_tabs {
            line.trim_start_matches('\t')
        } else {
            line
        };
        if cand == delim {
            break;
        }
        patch.push(cand);
    }
    let rest = lines.collect::<Vec<_>>().join("\n").trim().to_owned();
    if ["&&", "||", ";", "|"].iter().any(|op| rest.starts_with(op)) {
        return None;
    }
    Some((
        patch.join("\n").trim_end_matches('\n').to_owned(),
        dir,
        rest,
        header.starts_with(['\'', '"']),
    ))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PatchOperation {
    Write { path: PathBuf, contents: String },
    Delete { path: PathBuf },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PatchPlan {
    operations: Vec<PatchOperation>,
    summary: String,
}

impl PatchPlan {
    #[must_use]
    pub fn operations(&self) -> &[PatchOperation] {
        &self.operations
    }

    #[must_use]
    pub fn summary(&self) -> &str {
        &self.summary
    }
}

pub fn required_files(patch: &str) -> Result<Vec<PathBuf>, String> {
    Ok(required_files_from_hunks(&parse(patch)?))
}

fn required_files_from_hunks(hunks: &[Hunk]) -> Vec<PathBuf> {
    let (mut produced, mut retained, mut required) = (HashSet::new(), HashSet::new(), Vec::new());
    for hunk in hunks {
        match hunk {
            Hunk::AddFile { path, .. } => {
                produced.insert(path.clone());
            }
            Hunk::DeleteFile { path } => {
                produced.remove(path);
            }
            Hunk::UpdateFile {
                path, move_path, ..
            } => {
                if !produced.contains(path) && retained.insert(path.clone()) {
                    required.push(path.clone());
                }
                produced.remove(path);
                produced.insert(move_path.as_ref().unwrap_or(path).clone());
            }
        }
    }
    required
}

fn prepare_hunks(patch: &str, workspace: &Path) -> Result<(Vec<Hunk>, Vec<PathBuf>), String> {
    let hunks = parse(patch)?;
    validate_unique_targets(&hunks, |p| normalize_path(&resolve(workspace, p)))?;
    let required = required_files_from_hunks(&hunks);
    Ok((hunks, required))
}

pub fn plan(patch: &str, initial_files: &HashMap<PathBuf, String>) -> Result<PatchPlan, String> {
    let hunks = parse(patch)?;
    validate_unique_targets(&hunks, normalize_path)?;
    plan_hunks(
        hunks,
        initial_files,
        LENIENT_MATCHING.load(Ordering::Relaxed),
        normalize_path,
    )
}

fn plan_hunks(
    hunks: Vec<Hunk>,
    initial_files: &HashMap<PathBuf, String>,
    lenient: bool,
    resolve_target: impl Fn(&Path) -> PathBuf,
) -> Result<PatchPlan, String> {
    let mut files = initial_files.clone();
    let (mut ops, mut added, mut modified, mut deleted) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::<PathBuf>::new());
    for hunk in hunks {
        match hunk {
            Hunk::AddFile { path, contents } => {
                files.insert(path.clone(), contents.clone());
                let target = resolve_target(&path);
                if let Some(i) = deleted.iter().position(|d| resolve_target(d) == target) {
                    deleted.remove(i);
                    ops.retain(|op| {
                        !matches!(op, PatchOperation::Delete { path: d } if resolve_target(d) == target)
                    });
                    modified.push(path.clone());
                } else {
                    added.push(path.clone());
                }
                ops.push(PatchOperation::Write { path, contents });
            }
            Hunk::DeleteFile { path } => {
                files.remove(&path);
                ops.push(PatchOperation::Delete { path: path.clone() });
                deleted.push(path);
            }
            Hunk::UpdateFile {
                path,
                move_path,
                chunks,
            } => {
                let original = files
                    .get(&path)
                    .ok_or_else(|| format!("Failed to read file to update {}", path.display()))?;
                let updated = apply_chunks(original, &chunks, &path, lenient)?;
                let dest = match move_path {
                    Some(dest) => {
                        files.remove(&path);
                        ops.push(PatchOperation::Write {
                            path: dest.clone(),
                            contents: updated.clone(),
                        });
                        ops.push(PatchOperation::Delete { path });
                        dest
                    }
                    None => {
                        ops.push(PatchOperation::Write {
                            path: path.clone(),
                            contents: updated.clone(),
                        });
                        path
                    }
                };
                files.insert(dest.clone(), updated);
                modified.push(dest);
            }
        }
    }
    let mut summary = String::from("Success. Updated the following files:\n");
    for (op, list) in [('A', &added), ('M', &modified), ('D', &deleted)] {
        for path in list {
            let _ = writeln!(summary, "{op} {}", path.to_string_lossy());
        }
    }
    Ok(PatchPlan {
        operations: ops,
        summary,
    })
}

#[cfg(not(target_family = "wasm"))]
pub fn apply(patch: &str, workspace: &Path) -> Result<String, String> {
    apply_in(patch, workspace, LENIENT_MATCHING.load(Ordering::Relaxed))
}

#[cfg(not(target_family = "wasm"))]
fn apply_in(patch: &str, workspace: &Path, lenient: bool) -> Result<String, String> {
    let (hunks, required) = prepare_hunks(patch, workspace)?;
    let mut initial = HashMap::new();
    for path in required {
        let src = resolve(workspace, &path);
        let contents = std::fs::read_to_string(&src)
            .map_err(|e| format!("Failed to read file to update {}: {e}", src.display()))?;
        initial.insert(path, contents);
    }
    let plan = plan_hunks(hunks, &initial, lenient, |p| {
        normalize_path(&resolve(workspace, p))
    })?;
    for op in plan.operations() {
        match op {
            PatchOperation::Write { path, contents } => {
                let t = resolve(workspace, path);
                if let Some(parent) = t.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        format!(
                            "Failed to create parent directories for {}: {e}",
                            t.display()
                        )
                    })?;
                }
                std::fs::write(&t, contents.as_bytes())
                    .map_err(|e| format!("Failed to write file {}: {e}", t.display()))?;
            }
            PatchOperation::Delete { path } => {
                let t = resolve(workspace, path);
                std::fs::remove_file(&t)
                    .map_err(|e| format!("Failed to delete file {}: {e}", t.display()))?;
            }
        }
    }
    Ok(plan.summary().to_owned())
}

pub(crate) fn touched_paths(input: &serde_json::Value) -> Vec<String> {
    let Some(patch) = input.as_str().or_else(|| {
        input
            .as_object()?
            .get("input")
            .or_else(|| input.get("patch"))
            .and_then(serde_json::Value::as_str)
    }) else {
        return Vec::new();
    };
    parse(patch)
        .unwrap_or_default()
        .into_iter()
        .flat_map(|h| match h {
            Hunk::AddFile { path, .. } | Hunk::DeleteFile { path } => vec![path],
            Hunk::UpdateFile {
                path, move_path, ..
            } => std::iter::once(path).chain(move_path).collect(),
        })
        .map(|p| p.to_string_lossy().into_owned())
        .collect()
}

fn parse(patch: &str) -> Result<Vec<Hunk>, String> {
    let hunks = parse_patch(patch)?;
    if hunks.is_empty() {
        return Err("No files were modified.".to_owned());
    }
    Ok(hunks)
}

fn validate_unique_targets(
    hunks: &[Hunk],
    mut resolve: impl FnMut(&Path) -> PathBuf,
) -> Result<(), String> {
    let (mut targets, mut deleted) = (HashSet::new(), HashSet::new());
    for hunk in hunks {
        let (src, dst) = match hunk {
            Hunk::AddFile { path, .. } | Hunk::DeleteFile { path } => (path, None),
            Hunk::UpdateFile {
                path, move_path, ..
            } => (path, move_path.as_deref()),
        };
        if matches!(hunk, Hunk::AddFile { .. }) && deleted.remove(&resolve(src)) {
            continue;
        }
        for path in std::iter::once(src.as_path()).chain(dst) {
            let target = resolve(path);
            if matches!(hunk, Hunk::DeleteFile { .. }) {
                deleted.insert(target.clone());
            }
            if !targets.insert(target.clone()) {
                return Err(format!("multiple operations target {}", target.display()));
            }
        }
    }
    Ok(())
}

fn split_lines_with_endings(text: &str) -> (Vec<String>, Vec<Option<&'static str>>, &'static str) {
    let (mut lines, mut endings, bytes) = (Vec::new(), Vec::new(), text.as_bytes());
    let (mut lf, mut crlf, mut cr, mut start, mut i) = (0usize, 0usize, 0usize, 0usize, 0usize);
    while i < bytes.len() {
        let (end, step) = match bytes[i] {
            b'\r' if bytes.get(i + 1) == Some(&b'\n') => {
                crlf += 1;
                ("\r\n", 2)
            }
            b'\r' => {
                cr += 1;
                ("\r", 1)
            }
            b'\n' => {
                lf += 1;
                ("\n", 1)
            }
            _ => {
                i += 1;
                continue;
            }
        };
        lines.push(text[start..i].to_owned());
        endings.push(Some(end));
        i += step;
        start = i;
    }
    if start < text.len() {
        lines.push(text[start..].to_owned());
        endings.push(None);
    }
    let pref = if crlf > lf && crlf >= cr {
        "\r\n"
    } else if cr > lf && cr > crlf {
        "\r"
    } else {
        "\n"
    };
    (lines, endings, pref)
}

const DIAGNOSTIC_CONTEXT_LINES: usize = 8;
const DIAGNOSTIC_EXCERPT_MAX_CHARS: usize = 600;

fn try_lenient<T>(
    strict: Option<T>,
    lenient: bool,
    fallback: impl FnOnce() -> Option<T>,
    lenient_err: &mut Option<String>,
    err: impl FnOnce() -> String,
) -> Result<T, String> {
    if let Some(found) = strict {
        return Ok(found);
    }
    if lenient && let Some(found) = fallback() {
        lenient_err.get_or_insert_with(err);
        return Ok(found);
    }
    Err(err())
}

fn apply_chunks(
    original: &str,
    chunks: &[UpdateFileChunk],
    path: &Path,
    lenient: bool,
) -> Result<String, String> {
    let (has_bom, body) = match original.strip_prefix('\u{FEFF}') {
        Some(s) => (true, s),
        None => (false, original),
    };
    let trailing = body.ends_with(['\n', '\r']);
    let (mut lines, mut endings, pref) = split_lines_with_endings(body);
    let (mut lenient_err, mut reps, mut idx) = (None, Vec::new(), 0);

    for chunk in chunks {
        if let Some(ctx) = &chunk.change_context {
            let pat = [ctx.clone()];
            idx = try_lenient(
                seek_sequence(&lines, &pat, idx, false),
                lenient,
                || seek_lenient(&lines, &pat, idx, false),
                &mut lenient_err,
                || format!("Failed to find context '{}' in {}", pat[0], path.display()),
            )? + 1;
        }
        if chunk.old_lines.is_empty() {
            reps.push((lines.len(), 0, chunk.new_lines.clone()));
            continue;
        }
        let (found, old, new) = try_lenient(
            locate(&lines, chunk, idx, seek_sequence),
            lenient,
            || locate(&lines, chunk, idx, seek_lenient),
            &mut lenient_err,
            || missing_lines_error(path, &chunk.old_lines, &lines),
        )?;
        reps.push((found, old.len(), new.to_vec()));
        idx = found + old.len();
    }

    reps.sort_by_key(|(s, _, _)| *s);
    if let Some(err) = lenient_err
        && reps.windows(2).any(|p| p[0].0 + p[0].1 > p[1].0)
    {
        return Err(err);
    }
    for (start, old_len, new_lines) in reps.into_iter().rev() {
        let count = new_lines.len();
        lines.splice(start..start + old_len, new_lines);
        endings.splice(
            start..start + old_len,
            std::iter::repeat_n(Some(pref), count),
        );
    }
    let mut out = String::with_capacity(original.len());
    if has_bom {
        out.push('\u{FEFF}');
    }
    let last = lines.len().saturating_sub(1);
    for (i, (line, end)) in lines.into_iter().zip(endings).enumerate() {
        out.push_str(&line);
        if i < last || trailing {
            out.push_str(end.unwrap_or(pref));
        }
    }
    Ok(out)
}

fn line_tokens(line: &str) -> BTreeSet<&str> {
    let mut tokens: BTreeSet<&str> = line
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.is_empty() {
        tokens.extend(line.split_whitespace());
    }
    tokens
}

fn missing_lines_error(path: &Path, old_lines: &[String], original_lines: &[String]) -> String {
    let mut msg = format!(
        "Failed to find expected lines in {}:\n{}",
        path.display(),
        old_lines.join("\n")
    );
    let Some(target) = old_lines
        .iter()
        .map(|l| line_tokens(l))
        .find(|t| !t.is_empty())
    else {
        return msg;
    };
    let (best_idx, best_score) = original_lines
        .iter()
        .enumerate()
        .map(|(i, l)| (i, target.intersection(&line_tokens(l)).count()))
        .fold((0, 0), |best, cur| if cur.1 > best.1 { cur } else { best });
    if best_score == 0 {
        return msg;
    }
    let end = (best_idx.saturating_sub(3) + DIAGNOSTIC_CONTEXT_LINES).min(original_lines.len());
    let start = end.saturating_sub(DIAGNOSTIC_CONTEXT_LINES);
    let mut excerpt = format!("Closest matching lines (around line {}):", best_idx + 1);
    for (off, line) in original_lines[start..end].iter().enumerate() {
        let _ = write!(excerpt, "\n{}: {line}", start + off + 1);
    }
    if excerpt.chars().count() > DIAGNOSTIC_EXCERPT_MAX_CHARS
        && let Some((cut, _)) = excerpt
            .char_indices()
            .nth(DIAGNOSTIC_EXCERPT_MAX_CHARS.saturating_sub(3))
    {
        excerpt.truncate(cut);
        excerpt.push_str("...");
    }
    let _ = write!(msg, "\n\n{excerpt}");
    msg
}

#[doc(hidden)]
pub fn check_patch_parity_for_sim() -> Result<(), String> {
    let Hunk::UpdateFile { chunks, .. } =
        &parse_patch("*** Begin Patch\n*** Update File: a.txt\n@@\n-two\n+TWO\n*** End Patch")?[0]
    else {
        return Err("expected update hunk".to_owned());
    };
    for (kind, src, want) in [
        ("CRLF", "one\r\ntwo\r\nthree\r\n", "one\r\nTWO\r\nthree\r\n"),
        ("CR", "one\rtwo\rthree\r", "one\rTWO\rthree\r"),
    ] {
        let got = apply_chunks(src, chunks, Path::new("a.txt"), false)?;
        if got != want {
            return Err(format!("{kind} corrupted: {got:?}"));
        }
    }
    if heredoc("apply_patch <<'EOF'\n*** Begin Patch\n*** End Patch\nEOF\n&& pytest")?.is_some() {
        return Err("heredoc split compound && command".to_owned());
    }
    let Some((body, _, rest)) =
        heredoc("apply_patch <<-'EOF'\n\t*** Begin Patch\n\t*** End Patch\n\tEOF\n")?
    else {
        return Err("tab-stripped <<- heredoc not recognized".to_owned());
    };
    if !body.contains("*** Begin Patch") || !rest.is_empty() {
        return Err(format!(
            "unexpected tab-stripped heredoc: body={body:?} rest={rest:?}"
        ));
    }
    Ok(())
}

type Seek = fn(&[String], &[String], usize, bool) -> Option<usize>;

fn locate<'a>(
    lines: &[String],
    chunk: &'a UpdateFileChunk,
    start: usize,
    seek: Seek,
) -> Option<(usize, &'a [String], &'a [String])> {
    let (old, new) = (chunk.old_lines.as_slice(), chunk.new_lines.as_slice());
    if let Some(found) = seek(lines, old, start, chunk.is_end_of_file) {
        return Some((found, old, new));
    }
    let (_, old) = old.split_last().filter(|(last, _)| last.is_empty())?;
    let new = new
        .split_last()
        .filter(|(last, _)| last.is_empty())
        .map_or(new, |(_, rest)| rest);
    seek(lines, old, start, chunk.is_end_of_file).map(|found| (found, old, new))
}

fn seek_lenient(lines: &[String], pattern: &[String], start: usize, eof: bool) -> Option<usize> {
    seek_sequence(lines, pattern, 0, eof)
        .or_else(|| seek_whitespace(lines, pattern, start, eof))
        .or_else(|| seek_whitespace(lines, pattern, 0, eof))
}

fn resolve(workspace: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_owned()
    } else {
        workspace.join(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunks(patch: &str) -> Vec<UpdateFileChunk> {
        let Hunk::UpdateFile { chunks, .. } = &parse_patch(patch).expect("patch parses")[0] else {
            panic!("expected update hunk");
        };
        chunks.clone()
    }

    #[test]
    fn apply_chunks_preserves_utf8_bom_on_line_one_edits() {
        let c =
            chunks("*** Begin Patch\n*** Update File: bom.txt\n@@\n-first\n+FIRST\n*** End Patch");
        for (src, dst) in [
            ("\u{FEFF}first\nsecond\n", "\u{FEFF}FIRST\nsecond\n"),
            ("\u{FEFF}first\r\nsecond\r\n", "\u{FEFF}FIRST\r\nsecond\r\n"),
        ] {
            assert_eq!(
                apply_chunks(src, &c, Path::new("bom.txt"), false).expect("BOM"),
                dst
            );
        }
    }

    #[test]
    fn apply_chunks_mismatch_includes_bounded_closest_region_hint() {
        let c = chunks(
            "*** Begin Patch\n*** Update File: sample.rs\n@@\n-fn process_order(user_id: u64, total: u64) {\n+fn process_order(user_id: u64, total: u64) -> bool {\n*** End Patch",
        );
        let mut lines: Vec<String> = (1..=12).map(|n| format!("let filler_{n} = {n};")).collect();
        lines[7] = "fn process_order(user_id: u64, amount: u64) {".to_owned();
        let err = apply_chunks(
            &format!("{}\n", lines.join("\n")),
            &c,
            Path::new("sample.rs"),
            false,
        )
        .expect_err("mismatch");
        let hint = err
            .strip_prefix("Failed to find expected lines in sample.rs:\nfn process_order(user_id: u64, total: u64) {\n\n")
            .expect("hint");
        assert!(hint.contains("8: fn process_order(user_id: u64, amount: u64) {"));
        assert!(hint.chars().count() <= DIAGNOSTIC_EXCERPT_MAX_CHARS);
        assert!(hint.lines().skip(1).count() <= DIAGNOSTIC_CONTEXT_LINES);
    }

    #[test]
    fn apply_chunks_mismatch_hint_truncates_long_lines_to_600_chars() {
        let c = chunks(
            "*** Begin Patch\n*** Update File: wide.txt\n@@\n-target_token mismatch_value\n+target_token fixed\n*** End Patch",
        );
        let wide = format!("target_token {}", "x".repeat(250));
        let err = apply_chunks(
            &vec![wide.as_str(); 10].join("\n"),
            &c,
            Path::new("wide.txt"),
            false,
        )
        .expect_err("mismatch");
        let hint = err
            .strip_prefix(
                "Failed to find expected lines in wide.txt:\ntarget_token mismatch_value\n\n",
            )
            .expect("hint");
        assert!(hint.chars().count() <= DIAGNOSTIC_EXCERPT_MAX_CHARS);
        assert!(hint.ends_with("..."));
    }
}
