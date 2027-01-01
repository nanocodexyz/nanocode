use nanocode_process_contracts::{FileHost, ProcessFuture};
use std::fmt::Write as _;
use std::io::Write;
use std::path::Path;

const MAX_LINES: usize = 800;
const MAX_BYTES: usize = 46_080;
pub const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_PDF_BYTES: usize = 20 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FileContent {
    Text(String),
    Image { mime: &'static str, bytes: Vec<u8> },
    Pdf(Vec<u8>),
}

fn image_mime(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if b.get(..4) == Some(b"RIFF".as_slice()) && b.get(8..12) == Some(b"WEBP".as_slice()) {
        Some("image/webp")
    } else if b.len() >= 14 && b.starts_with(b"BM") {
        Some("image/bmp")
    } else {
        None
    }
}

fn check_size(path: &Path, len: usize, limit: usize, kind: &str) -> Result<(), String> {
    if len <= limit {
        return Ok(());
    }
    Err(format!(
        "cannot read {:?}: file size ({len} bytes) exceeds the {limit}-byte {kind} limit",
        path.display()
    ))
}

fn absolute(path: &str) -> Result<&Path, String> {
    let p = Path::new(path);
    if p.has_root() {
        Ok(p)
    } else {
        Err(format!(
            "declaring permissions: failed to parse path: {path} must be an absolute path: path is not absolute"
        ))
    }
}

pub(crate) async fn read_file(
    files: &dyn FileHost,
    workspace: &Path,
    path: &str,
    start: Option<i64>,
    end: Option<i64>,
    offset: Option<i64>,
) -> Result<FileContent, String> {
    let resolved = workspace.join(path);
    let file = resolved.as_path();
    if let Some(s) = start
        && s < 1
    {
        return Err(format!("invalid StartLine {s}: must be at least 1"));
    }
    if let Some(e) = end
        && e < 1
    {
        return Err(format!("invalid EndLine {e}: must be at least 1"));
    }
    if let (Some(s), Some(e)) = (start, end)
        && s > e
    {
        return Err(format!(
            "invalid line range: StartLine {s} is greater than EndLine {e}"
        ));
    }
    if let Some(o) = offset
        && o < 0
    {
        return Err(format!("invalid ByteOffset {o}: must be non-negative"));
    }
    let bytes = files.read_bytes(file).await?.ok_or("file does not exist")?;
    if bytes.is_empty() {
        return Ok(FileContent::Text("File is empty".to_owned()));
    }
    if bytes.starts_with(b"%PDF-") {
        check_size(file, bytes.len(), MAX_PDF_BYTES, "PDF")?;
        return Ok(FileContent::Pdf(bytes));
    }
    if bytes.contains(&0) || std::str::from_utf8(&bytes).is_err() {
        if let Some(mime) = image_mime(&bytes) {
            check_size(file, bytes.len(), MAX_IMAGE_BYTES, "image")?;
            return Ok(FileContent::Image { mime, bytes });
        }
        let img_ext = file
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| {
                ["png", "jpg", "jpeg", "gif", "webp", "bmp"]
                    .iter()
                    .any(|c| ext.eq_ignore_ascii_case(c))
            });
        if img_ext {
            return Err(format!(
                "file {:?} ({} bytes) cannot be read: unsupported or corrupt image",
                file.display(),
                bytes.len()
            ));
        }
    }
    Ok(FileContent::Text(render_text(&bytes, start, end, offset)))
}

fn render_text(bytes: &[u8], start: Option<i64>, end: Option<i64>, offset: Option<i64>) -> String {
    let text = String::from_utf8_lossy(bytes);
    let trailing = text.ends_with('\n');
    let mut lines: Vec<_> = text.split('\n').collect();
    if trailing {
        lines.pop();
    }
    let total = lines.len();
    let first = usize::try_from(start.unwrap_or(1))
        .unwrap_or(1)
        .clamp(1, total);
    let last = end
        .map_or(total, |e| usize::try_from(e).unwrap_or(total))
        .min(total)
        .min(first + MAX_LINES - 1)
        .max(first);
    let mut rendered = String::new();
    for (i, line) in lines.iter().enumerate().take(last).skip(first - 1) {
        let _ = writeln!(rendered, "{}: {}", i + 1, line.trim_end_matches('\r'));
    }
    let skip = usize::try_from(offset.unwrap_or(0)).unwrap_or(0);
    if skip == 0 && rendered.len() <= MAX_BYTES {
        rendered.pop();
        let mut out = format!("Showing lines {first}-{last} of {total}\n{rendered}");
        if !trailing && last == total {
            out.push_str("\n(no newline at end of file)");
        }
        return out;
    }
    let size = rendered.len();
    let from = rendered.floor_char_boundary(skip.min(size));
    let to = rendered.floor_char_boundary((from + MAX_BYTES).min(size));
    let mut out = format!(
        "Partial read (lines {first}-{last} of {total}). Showing bytes {from}-{to} of {size} in this line range"
    );
    if to < size {
        let _ = write!(
            out,
            ", truncated at the {MAX_BYTES}-byte limit. To read the rest of this line range, call this tool again with the same StartLine and EndLine and ByteOffset={to}"
        );
    }
    let _ = write!(out, ".\n{}", &rendered[from..to]);
    out
}

pub(crate) async fn write_file(
    files: &dyn FileHost,
    path: &str,
    content: &str,
    overwrite: bool,
    append: bool,
) -> Result<String, String> {
    let file = absolute(path)?;
    if overwrite && append {
        return Err("Overwrite and Append cannot both be true".to_owned());
    }
    let existing = files.read_bytes(file).await;
    if !matches!(existing, Ok(None)) && !overwrite && !append {
        return Err(format!(
            "{path} already exists. To overwrite it, retry with Overwrite=true. To edit it, view its contents first and use a code edit tool. Otherwise, choose a different file name"
        ));
    }
    match (append, existing) {
        (true, Ok(Some(mut bytes))) => {
            bytes.extend_from_slice(content.as_bytes());
            files.write_bytes(file, &bytes).await?;
        }
        (true, Err(e)) => return Err(e),
        _ => files.write(file, content).await?,
    }
    Ok("Created file.".to_owned())
}

pub(crate) async fn edit_file(
    files: &dyn FileHost,
    path: &str,
    target: &str,
    replacement: &str,
) -> Result<String, String> {
    let file = absolute(path)?;
    let Ok(Some(text)) = files.read(file).await else {
        return Err(format!(
            "{path} does not exist; the file may have been moved, renamed, or deleted"
        ));
    };
    let count = if target.is_empty() {
        0
    } else {
        text.matches(target).count()
    };
    let Some(first) = text.find(target).filter(|_| count > 0) else {
        return Err("target content not found in the file; the Target must exactly match existing file text, including whitespace".to_owned());
    };
    let line = text[..first].matches('\n').count() + 1;
    files
        .write(file, &text.replace(target, replacement))
        .await?;
    let noun = if count == 1 {
        "replacement"
    } else {
        "replacements"
    };
    Ok(format!(
        "Made {count} {noun} in {path} starting at line {line} (+{}/-{} lines).",
        replacement.lines().count(),
        target.lines().count()
    ))
}

pub struct LocalFiles;

fn local(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
        Ok(m) if m.is_dir() => Err("path is a directory, not a file".to_owned()),
        Ok(_) => std::fs::read(path).map(Some).map_err(|e| e.to_string()),
    }
}

fn ensure_parent(path: &Path) -> Result<(), String> {
    path.parent().map_or(Ok(()), |p| {
        std::fs::create_dir_all(p).map_err(|e| e.to_string())
    })
}

fn store(path: &Path, bytes: &[u8]) -> Result<(), String> {
    ensure_parent(path)?;
    std::fs::write(path, bytes).map_err(|e| e.to_string())
}

impl FileHost for LocalFiles {
    fn read<'a>(&'a self, path: &'a Path) -> ProcessFuture<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            local(path)?
                .map(|b| String::from_utf8(b).map_err(|e| e.to_string()))
                .transpose()
        })
    }

    fn write<'a>(
        &'a self,
        path: &'a Path,
        contents: &'a str,
    ) -> ProcessFuture<'a, Result<(), String>> {
        Box::pin(async move { store(path, contents.as_bytes()) })
    }

    fn remove<'a>(&'a self, path: &'a Path) -> ProcessFuture<'a, Result<(), String>> {
        Box::pin(async move { std::fs::remove_file(path).map_err(|e| e.to_string()) })
    }

    fn append<'a>(
        &'a self,
        path: &'a Path,
        contents: &'a str,
    ) -> ProcessFuture<'a, Result<(), String>> {
        Box::pin(async move {
            ensure_parent(path)?;
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .and_then(|mut f| f.write_all(contents.as_bytes()))
                .map_err(|e| e.to_string())
        })
    }

    fn read_bytes<'a>(
        &'a self,
        path: &'a Path,
    ) -> ProcessFuture<'a, Result<Option<Vec<u8>>, String>> {
        Box::pin(async move { local(path) })
    }

    fn write_bytes<'a>(
        &'a self,
        path: &'a Path,
        bytes: &'a [u8],
    ) -> ProcessFuture<'a, Result<(), String>> {
        Box::pin(async move { store(path, bytes) })
    }
}
