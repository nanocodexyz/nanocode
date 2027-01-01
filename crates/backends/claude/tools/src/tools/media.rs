use crate::tools::{ImageSource, SessionEnvironment, ToolOutput, ToolResultBlock};
use nanocode_image::{DecodeError, Encoding, Format, Image, Pixels};
use nanocode_sys::base64::STANDARD;
#[cfg(unix)]
use nanocode_sys::libc;
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc::{self, RecvTimeoutError, Sender},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MAX_SOURCE: usize = 16 * 1024 * 1024;
const MAX_IMAGE: usize = 5 * 1024 * 1024;
const MAX_IMAGE_EDGE: u32 = 2576;
const TARGET_RAW_IMAGE: usize = MAX_IMAGE / 4 * 3;
const MAX_MEDIA: usize = 20 * 1024 * 1024;
const PDF_PAGES_AT_ONCE: u32 = 10;
const PDF_PAGES_PER_READ: u32 = 20;
const PDFINFO_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_TEXT: usize = 64 * 1024;
const MAX_BLOCKS: usize = 256;

#[derive(Clone, Debug)]
pub struct MediaReadOptions {
    pub pdfinfo: PathBuf,
    pub pdftoppm: PathBuf,
}

impl Default for MediaReadOptions {
    fn default() -> Self {
        Self {
            pdfinfo: "pdfinfo".into(),
            pdftoppm: "pdftoppm".into(),
        }
    }
}

pub(crate) fn read(
    path: &Path,
    input: &Value,
    options: &MediaReadOptions,
    session: Option<&SessionEnvironment>,
) -> Result<Option<ToolOutput>, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut prefix = [0; 16];
    let count = File::open(path)
        .and_then(|mut f| f.read(&mut prefix))
        .map_err(|e| format!("read: {e}"))?;
    let pdf = prefix[..count].starts_with(b"%PDF-") || ext == "pdf";
    let is_image = nanocode_image::guess_format(&prefix[..count]).is_some()
        || matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp");
    if !pdf && !is_image && ext != "ipynb" {
        return Ok(None);
    }
    if !pdf && input.get("pages").is_some() {
        return Err("pages is only applicable to PDF files".into());
    }
    if (pdf || is_image) && (input.get("offset").is_some() || input.get("limit").is_some()) {
        return Err(
            "offset and limit apply to text lines or notebook cells; use pages for PDF files"
                .into(),
        );
    }
    if pdf && input.get("pages").is_none() {
        return read_whole_pdf(path, options, session).map(Some);
    }
    let bytes = read_limited(path, MAX_SOURCE as u64, "read media")?;
    if bytes.len() > MAX_SOURCE {
        return Err(format!(
            "media exceeds {} MiB limit",
            MAX_SOURCE / (1024 * 1024)
        ));
    }
    if pdf {
        return read_pdf(&bytes, input, options, session).map(Some);
    }
    if is_image {
        return Ok(Some(
            ToolOutput::content(vec![image_block(&bytes)?])
                .with_metadata(json!({"kind": "image", "bytes": bytes.len()})),
        ));
    }
    read_notebook(&bytes, input).map(Some)
}

fn read_limited(path: &Path, max: u64, label: &str) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|f| f.take(max + 1).read_to_end(&mut bytes))
        .map_err(|e| format!("{label}: {e}"))?;
    Ok(bytes)
}

fn image_block(bytes: &[u8]) -> Result<ToolResultBlock, String> {
    if bytes.len() > MAX_SOURCE {
        return Err("image source exceeds 16 MiB limit".into());
    }
    let format = nanocode_image::guess_format(bytes)
        .ok_or_else(|| format!("invalid image: {}", DecodeError::UnknownFormat))?;
    let source = super::image::media_type(format)?;
    let mut mime = source.unwrap_or("image/png");
    let decoded = super::image::decode(bytes, format)?;
    let (w, h) = fit_within(decoded.width(), decoded.height());
    let scaled = (w, h) != (decoded.width(), decoded.height());
    let resized = if scaled {
        nanocode_image::lanczos3(&decoded, w, h)
    } else {
        decoded
    };
    let mut encoded = if scaled || source.is_none() {
        mime = "image/png";
        nanocode_image::encode_png(&resized)
    } else {
        bytes.to_vec()
    };
    if encoded.len() > TARGET_RAW_IMAGE {
        let rgb: Vec<u8> = resized
            .to_rgba8()
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| {
                let a = u16::from(p[3]);
                [0, 1, 2].map(|i| ((u16::from(p[i]) * a + 255 * (255 - a) + 127) / 255) as u8)
            })
            .collect();
        let flat = Image::new(resized.width(), resized.height(), Pixels::Rgb8(rgb))
            .ok_or("image compression: inconsistent dimensions")?;
        for quality in [80, 60, 40, 20] {
            encoded = nanocode_image::encode(Encoding {
                exif: None,
                format: Format::Jpeg,
                icc_profile: None,
                image: &flat,
                quality,
            })
            .map_err(|e| format!("image compression: {e}"))?;
            if encoded.len() <= TARGET_RAW_IMAGE {
                break;
            }
        }
        mime = "image/jpeg";
    }
    if encoded.len() > MAX_IMAGE {
        return Err("normalized image exceeds 5 MiB".into());
    }
    nanocode_image::remember(&encoded, resized.width(), resized.height());
    Ok(ToolResultBlock::Image {
        source: ImageSource::Base64 {
            media_type: mime.into(),
            data: STANDARD.encode(&encoded),
        },
    })
}

fn fit_within(width: u32, height: u32) -> (u32, u32) {
    let limit = f64::from(MAX_IMAGE_EDGE);
    let (w, h) = (f64::from(width), f64::from(height));
    let (w, h) = if w > limit {
        (limit, (h * limit / w).round())
    } else {
        (w, h)
    };
    let (w, h) = if h > limit {
        ((w * limit / h).round(), limit)
    } else {
        (w, h)
    };
    (w.max(1.0) as u32, h.max(1.0) as u32)
}

fn page_range(input: &Value, total: u32) -> Result<(u32, u32), String> {
    let Some(value) = input.get("pages") else {
        if total > 10 {
            return Err(format!(
                "PDF has {total} pages; specify pages (max 20 per request)"
            ));
        }
        return Ok((1, total));
    };
    let value = value
        .as_str()
        .ok_or("invalid pages; use a page or inclusive range such as 1-5")?;
    if value.len() > 32 {
        return Err("invalid pages".into());
    }
    let mut parts = value.split('-');
    let start = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or("invalid pages")?;
    let end = parts
        .next()
        .map_or(Ok(start), |s| s.parse::<u32>().map_err(|_| "invalid pages"))?;
    if parts.next().is_some() || start == 0 || end < start || end > total {
        return Err(format!("pages must be within 1-{total}"));
    }
    if end - start >= 20 {
        return Err("PDF reads are limited to 20 pages per request".into());
    }
    Ok((start, end))
}

fn run_cmd(
    bin: &Path,
    args: &[&str],
    path: &Path,
    session: Option<&SessionEnvironment>,
    max: usize,
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    let mut cmd = Command::new(bin);
    cmd.args(args).arg(path).env("LC_ALL", "C");
    SessionEnvironment::apply_or_clear(session, &mut cmd);
    helper(&mut cmd, max, deadline)
}

fn parse_pages(info: &str) -> Option<u32> {
    info.lines()
        .find_map(|l| l.strip_prefix("Pages:").and_then(|n| n.trim().parse().ok()))
}

fn read_whole_pdf(
    path: &Path,
    options: &MediaReadOptions,
    session: Option<&SessionEnvironment>,
) -> Result<ToolOutput, String> {
    let pages = run_cmd(
        &options.pdfinfo,
        &[],
        path,
        session,
        16 * 1024,
        Instant::now() + PDFINFO_TIMEOUT,
    )
    .ok()
    .and_then(|b| parse_pages(&String::from_utf8(b).ok()?));
    if let Some(pages) = pages.filter(|&n| n > PDF_PAGES_AT_ONCE) {
        return Err(format!(
            "This PDF has {pages} pages, which is too many to read at once. Use the pages parameter to read specific page ranges (e.g., pages: \"1-5\"). Maximum {PDF_PAGES_PER_READ} pages per request."
        ));
    }
    let bytes = read_limited(path, super::text_files::MAX_PDF_BYTES, "read")?;
    let text = super::text_files::pdf_read(path, &bytes)?;
    Ok(ToolOutput::content(vec![
        ToolResultBlock::Text { text },
        ToolResultBlock::Document {
            file_data: format!("data:application/pdf;base64,{}", STANDARD.encode(&bytes)),
        },
    ])
    .with_metadata(json!({"kind": "pdf", "bytes": bytes.len()})))
}

fn read_pdf(
    bytes: &[u8],
    input: &Value,
    options: &MediaReadOptions,
    session: Option<&SessionEnvironment>,
) -> Result<ToolOutput, String> {
    if !bytes.starts_with(b"%PDF-") {
        return Err("invalid PDF header".into());
    }
    let mut snapshot =
        nanocode_platform::TemporaryFile::new().map_err(|e| format!("PDF snapshot: {e}"))?;
    snapshot
        .write_all(bytes)
        .and_then(|()| snapshot.flush())
        .map_err(|e| format!("PDF snapshot: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let info = String::from_utf8(run_cmd(
        &options.pdfinfo,
        &[],
        snapshot.path(),
        session,
        16 * 1024,
        deadline,
    )?)
    .map_err(|_| "pdfinfo returned invalid text")?;
    if info
        .lines()
        .any(|l| l.starts_with("Encrypted:") && l.split_whitespace().nth(1) != Some("no"))
    {
        return Err("encrypted PDFs are not supported".into());
    }
    let pages = parse_pages(&info)
        .filter(|&n| n > 0)
        .ok_or("PDF has no readable pages")?;
    let (first, last) = page_range(input, pages)?;
    let (mut blocks, mut size) = (Vec::new(), 0);
    for page in first..=last {
        let p = page.to_string();
        let args = [
            "-f",
            &p,
            "-l",
            &p,
            "-singlefile",
            "-scale-to",
            "1600",
            "-png",
        ];
        let raster = run_cmd(
            &options.pdftoppm,
            &args,
            snapshot.path(),
            session,
            MAX_IMAGE,
            deadline,
        )?;
        size += raster.len();
        if size > MAX_MEDIA {
            return Err("PDF rendered output exceeds 20 MiB; request fewer pages".into());
        }
        blocks.push(ToolResultBlock::Text {
            text: format!("PDF page {page} of {pages}\n"),
        });
        blocks.push(image_block(&raster)?);
    }
    Ok(ToolOutput::content(blocks).with_metadata(
        json!({"kind": "pdf", "total_pages": pages, "first_page": first, "last_page": last}),
    ))
}

fn spawn_reader(
    stream: impl Read + Send + 'static,
    max: usize,
    is_out: bool,
    send: Sender<(bool, Result<Vec<u8>, String>)>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let (kind, limit_err) = if is_out {
            ("output", "PDF helper output exceeds limit")
        } else {
            ("diagnostic", "PDF helper diagnostics exceed limit")
        };
        let res = stream
            .take((max + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("PDF helper {kind}: {e}"))
            .and_then(|_| {
                if bytes.len() > max {
                    Err(limit_err.into())
                } else {
                    Ok(bytes)
                }
            });
        let _ = send.send((is_out, res));
    })
}

fn helper(command: &mut Command, max: usize, deadline: Instant) -> Result<Vec<u8>, String> {
    if Instant::now() >= deadline {
        return Err("PDF rendering exceeded 30 seconds".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("PDF helper unavailable: {e}; install Poppler pdfinfo and pdftoppm or configure MediaReadOptions"))?;
    let stdout = child.stdout.take().ok_or("PDF helper stdout unavailable")?;
    let stderr = child.stderr.take().ok_or("PDF helper stderr unavailable")?;
    let (send, recv) = mpsc::channel();
    let threads = [
        spawn_reader(stdout, max, true, send.clone()),
        spawn_reader(stderr, 16 * 1024, false, send),
    ];
    let result = (|| {
        let (mut out, mut err) = (None, None);
        while out.is_none() || err.is_none() {
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(10));
            if wait.is_zero() {
                return Err("PDF rendering exceeded 30 seconds".into());
            }
            match recv.recv_timeout(wait) {
                Ok((true, bytes)) => out = Some(bytes?),
                Ok((false, bytes)) => err = Some(bytes?),
                Err(RecvTimeoutError::Timeout) => {}
                Err(_) => return Err("PDF helper output disconnected".into()),
            }
        }
        loop {
            if let Some(status) = child
                .try_wait()
                .map_err(|e| format!("PDF helper wait: {e}"))?
            {
                if !status.success() {
                    return Err(format!(
                        "PDF helper failed: {}",
                        String::from_utf8_lossy(&err.unwrap_or_default()).trim()
                    ));
                }
                return Ok(out.unwrap_or_default());
            }
            if Instant::now() >= deadline {
                return Err("PDF rendering exceeded 30 seconds".into());
            }
            thread::sleep(Duration::from_millis(10));
        }
    })();
    #[cfg(unix)]
    let _ = nanocode_platform::unix::signal_group(child.id() as i32, libc::SIGKILL);
    if result.is_err() {
        let _ = child.kill();
    }
    let _ = child.wait();
    for handle in threads {
        if handle.is_finished() {
            let _ = handle.join();
        }
    }
    result
}

fn notebook_text(value: &Value) -> Result<String, String> {
    match value {
        Value::String(text) => Ok(text.clone()),
        Value::Array(parts) => parts
            .iter()
            .map(|p| {
                p.as_str()
                    .ok_or_else(|| "invalid notebook text array".to_owned())
            })
            .collect::<Result<Vec<_>, _>>()
            .map(|p| p.concat()),
        _ => Err("invalid notebook text".into()),
    }
}

fn push_text(
    blocks: &mut Vec<ToolResultBlock>,
    used: &mut usize,
    text: String,
) -> Result<(), String> {
    *used += text.len();
    if *used > MAX_TEXT || blocks.len() >= MAX_BLOCKS {
        return Err(
            "notebook output exceeds limit; use offset and limit to select fewer cells".into(),
        );
    }
    blocks.push(ToolResultBlock::Text { text });
    Ok(())
}

fn notebook_output(
    output: &Value,
    blocks: &mut Vec<ToolResultBlock>,
    text_bytes: &mut usize,
    media_bytes: &mut usize,
) -> Result<(), String> {
    if let Some(text) = output.get("text") {
        push_text(blocks, text_bytes, notebook_text(text)?)?;
    }
    if output.get("output_type").and_then(Value::as_str) == Some("error") {
        let ename = output
            .get("ename")
            .and_then(Value::as_str)
            .unwrap_or("Error");
        let evalue = output.get("evalue").and_then(Value::as_str).unwrap_or("");
        let tb = output
            .get("traceback")
            .map(notebook_text)
            .transpose()?
            .unwrap_or_default();
        push_text(blocks, text_bytes, format!("{ename}: {evalue}\n{tb}\n"))?;
    }
    let Some(data) = output.get("data").and_then(Value::as_object) else {
        return Ok(());
    };
    let mut image = false;
    for mime in ["image/png", "image/jpeg", "image/gif", "image/webp"] {
        if let Some(value) = data.get(mime) {
            let encoded = notebook_text(value)?;
            if encoded.len() > MAX_IMAGE * 4 / 3 + 1024 {
                return Err("notebook image exceeds 5 MiB limit".into());
            }
            let cleaned: String = encoded
                .chars()
                .filter(|c| !c.is_ascii_whitespace())
                .collect();
            let bytes = STANDARD
                .decode(cleaned)
                .map_err(|e| format!("invalid notebook image base64: {e}"))?;
            *media_bytes += bytes.len();
            if *media_bytes > MAX_MEDIA || blocks.len() >= MAX_BLOCKS {
                return Err("notebook media output exceeds limit; select fewer cells".into());
            }
            let actual = nanocode_image::guess_format(&bytes)
                .and_then(|f| super::image::media_type(f).ok().flatten());
            if actual != Some(mime) {
                return Err("notebook image MIME type does not match its bytes".into());
            }
            blocks.push(image_block(&bytes)?);
            image = true;
            break;
        }
    }
    if let Some(text) = data.get("text/plain") {
        push_text(blocks, text_bytes, notebook_text(text)?)?;
    } else if !image {
        for (mime, value) in data {
            let text = if mime != "application/json" && (value.is_string() || value.is_array()) {
                notebook_text(value)?
            } else {
                value.to_string()
            };
            push_text(blocks, text_bytes, format!("Output ({mime})\n{text}\n"))?;
        }
    }
    Ok(())
}

fn read_notebook(bytes: &[u8], input: &Value) -> Result<ToolOutput, String> {
    let notebook: Value =
        serde_json::from_slice(bytes).map_err(|e| format!("invalid notebook JSON: {e}"))?;
    if notebook.get("nbformat").and_then(Value::as_u64) != Some(4) {
        return Err("Read supports nbformat 4 notebooks".into());
    }
    let cells = notebook
        .get("cells")
        .and_then(Value::as_array)
        .ok_or("notebook has no cells array")?;
    let offset = input
        .get("offset")
        .map_or(Some(1), Value::as_u64)
        .filter(|&n| n > 0)
        .ok_or("invalid offset")?;
    let limit = input
        .get("limit")
        .map_or(Some(2000), Value::as_u64)
        .filter(|&n| n > 0)
        .ok_or("invalid limit")?;
    let (mut blocks, mut text_bytes, mut media_bytes) = (Vec::new(), 0, 0);
    for (index, cell) in cells
        .iter()
        .enumerate()
        .skip(offset.saturating_sub(1).min(usize::MAX as u64) as usize)
        .take(limit.min(2000) as usize)
    {
        let kind = cell
            .get("cell_type")
            .and_then(Value::as_str)
            .ok_or("notebook cell has no cell_type")?;
        let id = cell
            .get("id")
            .and_then(Value::as_str)
            .map_or_else(|| index.to_string(), str::to_owned);
        let source = notebook_text(cell.get("source").ok_or("notebook cell has no source")?)?;
        push_text(
            &mut blocks,
            &mut text_bytes,
            format!("Cell {id} ({kind}, index {index})\n{source}\n"),
        )?;
        for output in cell
            .get("outputs")
            .map(|o| o.as_array().ok_or("notebook outputs must be an array"))
            .transpose()?
            .into_iter()
            .flatten()
        {
            notebook_output(output, &mut blocks, &mut text_bytes, &mut media_bytes)?;
        }
    }
    if blocks.is_empty() {
        blocks.push(ToolResultBlock::Text {
            text: "No notebook cells in the requested range.\n".into(),
        });
    }
    Ok(ToolOutput::content(blocks)
        .with_metadata(json!({"kind": "notebook", "total_cells": cells.len(), "offset": offset})))
}
