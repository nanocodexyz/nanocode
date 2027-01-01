use std::{
    fmt::Display,
    path::{Component, Path, PathBuf},
};

const BEGIN: &str = "*** Begin Patch";
const END: &str = "*** End Patch";

pub(super) enum Hunk {
    AddFile {
        path: PathBuf,
        contents: String,
    },
    DeleteFile {
        path: PathBuf,
    },
    UpdateFile {
        path: PathBuf,
        move_path: Option<PathBuf>,
        chunks: Vec<UpdateFileChunk>,
    },
}

#[derive(Default, Clone)]
pub(super) struct UpdateFileChunk {
    pub(super) change_context: Option<String>,
    pub(super) old_lines: Vec<String>,
    pub(super) new_lines: Vec<String>,
    pub(super) is_end_of_file: bool,
}

#[derive(Clone, Copy)]
enum Mode {
    Started,
    Add,
    Delete,
    Update(usize),
    Ended,
}

pub(super) fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir
                if matches!(out.components().next_back(), Some(Component::Normal(_))) =>
            {
                out.pop();
            }
            Component::ParentDir if out.has_root() => {}
            _ => out.push(comp.as_os_str()),
        }
    }
    out
}

fn bad_hunk(line: usize, msg: impl Display) -> String {
    format!("invalid hunk at line {line}, {msg}")
}

fn unexpected(line: usize, text: &str) -> String {
    bad_hunk(
        line,
        format!(
            "Unexpected line found in update hunk: '{text}'. Every line should start with ' ' (context line), '+' (added line), or '-' (removed line)"
        ),
    )
}

fn expected_ctx(line: usize, text: &str) -> String {
    bad_hunk(
        line,
        format!("Expected update hunk to start with a @@ context marker, got: '{text}'"),
    )
}

fn bad_header(line: usize, trimmed: &str) -> String {
    bad_hunk(
        line,
        format!(
            "'{trimmed}' is not a valid hunk header. Valid hunk headers: '*** Add File: {{path}}', '*** Delete File: {{path}}', '*** Update File: {{path}}'"
        ),
    )
}

fn check_boundaries<'a>(lines: &'a [&'a str]) -> Result<&'a [&'a str], String> {
    let strict = |s: &'a [&'a str]| match (s.first().map(|l| l.trim()), s.last().map(|l| l.trim()))
    {
        (Some(BEGIN), Some(END)) => Ok(s),
        (Some(first), _) if first != BEGIN => {
            Err("invalid patch: The first line of the patch must be '*** Begin Patch'".to_owned())
        }
        _ => Err("invalid patch: The last line of the patch must be '*** End Patch'".to_owned()),
    };
    strict(lines).or_else(|err| match lines {
        [first, .., last]
            if lines.len() >= 4
                && matches!(*first, "<<EOF" | "<<'EOF'" | "<<\"EOF\"")
                && last.ends_with("EOF") =>
        {
            strict(&lines[1..lines.len() - 1])
        }
        _ => Err(err),
    })
}

fn finish_update(hunks: &[Hunk], mode: Mode, line: &str, line_no: usize) -> Result<(), String> {
    let Some(Hunk::UpdateFile { path, chunks, .. }) = hunks.last() else {
        return Ok(());
    };
    if chunks.is_empty()
        && let Mode::Update(hunk_line) = mode
    {
        return Err(bad_hunk(
            hunk_line,
            format!("Update file hunk for path '{}' is empty", path.display()),
        ));
    }
    if chunks
        .last()
        .is_some_and(|c| c.old_lines.is_empty() && c.new_lines.is_empty())
    {
        return Err(if line == END {
            bad_hunk(line_no, "Update hunk does not contain any lines")
        } else {
            unexpected(line_no, line)
        });
    }
    Ok(())
}

fn try_header(
    hunks: &mut Vec<Hunk>,
    mode: &mut Mode,
    env_id: &mut Option<String>,
    header: &str,
    line_no: usize,
) -> Result<bool, String> {
    if matches!(mode, Mode::Started)
        && let Some(rest) = header.strip_prefix("*** Environment ID:")
    {
        if env_id.is_some() {
            return Err(
                "invalid patch: apply_patch environment_id cannot be specified more than once"
                    .to_owned(),
            );
        }
        let id = rest.trim();
        if id.is_empty() {
            return Err("invalid patch: apply_patch environment_id cannot be empty".to_owned());
        }
        *env_id = Some(id.to_owned());
        return Ok(true);
    }
    let (next_mode, hunk) = if header == END {
        (Mode::Ended, None)
    } else if let Some(p) = header.strip_prefix("*** Add File: ") {
        (
            Mode::Add,
            Some(Hunk::AddFile {
                path: normalize_path(Path::new(p)),
                contents: String::new(),
            }),
        )
    } else if let Some(p) = header.strip_prefix("*** Delete File: ") {
        (
            Mode::Delete,
            Some(Hunk::DeleteFile {
                path: normalize_path(Path::new(p)),
            }),
        )
    } else if let Some(p) = header.strip_prefix("*** Update File: ") {
        (
            Mode::Update(line_no),
            Some(Hunk::UpdateFile {
                path: normalize_path(Path::new(p)),
                move_path: None,
                chunks: Vec::new(),
            }),
        )
    } else {
        return Ok(false);
    };
    finish_update(hunks, *mode, header, line_no)?;
    if let Some(h) = hunk {
        hunks.push(h);
    }
    *mode = next_mode;
    Ok(true)
}

pub(super) fn parse_patch(patch: &str) -> Result<Vec<Hunk>, String> {
    let lines: Vec<&str> = patch.trim().lines().collect();
    let patch_lines = check_boundaries(&lines)?;
    let (mut hunks, mut mode, mut env_id) = (Vec::new(), Mode::Started, None);

    for (index, &line) in patch_lines[1..].iter().enumerate() {
        let line_no = index + 2;
        let trimmed = line.trim();
        if line_no == patch_lines.len() && trimmed == END {
            finish_update(&hunks, mode, trimmed, line_no)?;
            mode = Mode::Ended;
            continue;
        }
        match mode {
            Mode::Started | Mode::Delete => {
                if !try_header(&mut hunks, &mut mode, &mut env_id, trimmed, line_no)? {
                    return Err(bad_header(line_no, trimmed));
                }
            }
            Mode::Add => {
                if try_header(&mut hunks, &mut mode, &mut env_id, trimmed, line_no)? {
                    continue;
                }
                let Some(added) = line.strip_prefix('+') else {
                    return Err(bad_header(line_no, trimmed));
                };
                if let Some(Hunk::AddFile { contents, .. }) = hunks.last_mut() {
                    contents.push_str(added);
                    contents.push('\n');
                }
            }
            Mode::Update(_) => {
                let uline = line.trim_end();
                if try_header(&mut hunks, &mut mode, &mut env_id, uline, line_no)? {
                    continue;
                }
                let Some(Hunk::UpdateFile {
                    move_path, chunks, ..
                }) = hunks.last_mut()
                else {
                    return Err(unexpected(line_no, line));
                };
                let is_ctx = uline == "@@" || uline.starts_with("@@ ");
                let empty_last = chunks
                    .last()
                    .is_some_and(|c| c.old_lines.is_empty() && c.new_lines.is_empty());
                if chunks.last().is_some_and(|c| c.is_end_of_file) {
                    if uline.is_empty() {
                        continue;
                    }
                    if !is_ctx {
                        return Err(expected_ctx(line_no, line));
                    }
                }
                if chunks.is_empty()
                    && move_path.is_none()
                    && let Some(dest) = uline.strip_prefix("*** Move to: ")
                {
                    *move_path = Some(normalize_path(Path::new(dest)));
                } else if is_ctx {
                    if empty_last {
                        return Err(unexpected(line_no, line));
                    }
                    chunks.push(UpdateFileChunk {
                        change_context: uline.strip_prefix("@@ ").map(str::to_owned),
                        ..Default::default()
                    });
                } else if uline == "*** End of File" {
                    if empty_last {
                        return Err(bad_hunk(line_no, "Update hunk does not contain any lines"));
                    }
                    if let Some(c) = chunks.last_mut() {
                        c.is_end_of_file = true;
                    }
                } else if line.is_empty() || line.starts_with([' ', '+', '-']) {
                    if chunks.is_empty() {
                        chunks.push(UpdateFileChunk::default());
                    }
                    let c = chunks.last_mut().expect("non-empty chunks");
                    match line.as_bytes().first() {
                        Some(b'+') => c.new_lines.push(line[1..].to_owned()),
                        Some(b'-') => c.old_lines.push(line[1..].to_owned()),
                        Some(b' ') => {
                            c.old_lines.push(line[1..].to_owned());
                            c.new_lines.push(line[1..].to_owned());
                        }
                        _ => {
                            c.old_lines.push(String::new());
                            c.new_lines.push(String::new());
                        }
                    }
                } else if chunks
                    .last()
                    .is_some_and(|c| !c.old_lines.is_empty() || !c.new_lines.is_empty())
                {
                    return Err(expected_ctx(line_no, line));
                } else {
                    return Err(unexpected(line_no, line));
                }
            }
            Mode::Ended if !trimmed.is_empty() => {
                return Err(
                    "invalid patch: The last line of the patch must be '*** End Patch'".to_owned(),
                );
            }
            Mode::Ended => {}
        }
    }
    if !matches!(mode, Mode::Ended) {
        return Err("invalid patch: The last line of the patch must be '*** End Patch'".to_owned());
    }
    Ok(hunks)
}

fn find_window(
    lines: &[String],
    pattern: &[String],
    start: usize,
    eof: bool,
    mut matches: impl FnMut(&str, &str) -> bool,
) -> Option<usize> {
    if pattern.is_empty() {
        return Some(start);
    }
    let max_start = lines.len().checked_sub(pattern.len())?;
    let from = if eof { max_start.max(start) } else { start };
    (from..=max_start).find(|&i| {
        lines[i..i + pattern.len()]
            .iter()
            .zip(pattern)
            .all(|(a, b)| matches(a, b))
    })
}

fn normalise(s: &str) -> String {
    s.trim()
        .chars()
        .map(|c| match c {
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            '\u{2018}'..='\u{201B}' => '\'',
            '\u{201C}'..='\u{201F}' => '"',
            '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
            other => other,
        })
        .collect()
}

pub(super) fn seek_sequence(
    lines: &[String],
    pattern: &[String],
    start: usize,
    eof: bool,
) -> Option<usize> {
    [
        (|a, b| a == b) as fn(&str, &str) -> bool,
        |a, b| a.trim_end() == b.trim_end(),
        |a, b| a.trim() == b.trim(),
        |a, b| normalise(a) == normalise(b),
    ]
    .into_iter()
    .find_map(|eq| find_window(lines, pattern, start, eof, eq))
}

pub(super) fn seek_whitespace(
    lines: &[String],
    pattern: &[String],
    start: usize,
    eof: bool,
) -> Option<usize> {
    find_window(lines, pattern, start, eof, |a, b| {
        a.split_whitespace().eq(b.split_whitespace())
    })
}
