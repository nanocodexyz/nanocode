use crate::path::resolve_to_cwd;
use crate::truncate::{
    DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, TruncatedBy, format_size, truncate_head,
};
use nanocode_process_contracts::FileHost;
use serde_json::Value;
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadOutput {
    Text(String),
    Image {
        text: String,
        mime: &'static str,
        data_base64: String,
    },
    Pdf {
        text: String,
        data_base64: String,
        filename: Option<String>,
    },
}

fn image_mime(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if b.len() >= 12 && b.starts_with(b"RIFF") && &b[8..12] == b"WEBP" {
        Some("image/webp")
    } else if b.starts_with(b"BM") {
        Some("image/bmp")
    } else {
        None
    }
}

fn encode_base64(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for c in input.chunks(3) {
        let b = |i| c.get(i).copied().map_or(0, u32::from);
        let t = (b(0) << 16) | (b(1) << 8) | b(2);
        out.push(T[((t >> 18) & 0x3F) as usize] as char);
        out.push(T[((t >> 12) & 0x3F) as usize] as char);
        out.push(if c.len() > 1 {
            T[((t >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            T[(t & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn num_arg(args: &Value, key: &str) -> Option<usize> {
    let v = args.get(key)?;
    v.as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .or_else(|| {
            v.as_i64()
                .filter(|&n| n >= 0)
                .and_then(|n| usize::try_from(n).ok())
        })
        .or_else(|| {
            v.as_f64()
                .filter(|n| n.is_finite() && *n >= 0.0)
                .map(|n| n.trunc() as usize)
        })
}

pub async fn run(files: &dyn FileHost, cwd: &Path, args: &Value) -> Result<ReadOutput, String> {
    let raw_path = args
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| "Missing required parameter: path".to_owned())?;
    let (offset, limit) = (num_arg(args, "offset"), num_arg(args, "limit"));
    let abs = resolve_to_cwd(raw_path, cwd);
    let bytes = files.read_bytes(&abs).await?.ok_or_else(|| {
        format!(
            "ENOENT: no such file or directory, open '{}'",
            abs.display()
        )
    })?;

    if bytes.starts_with(b"%PDF-") {
        return Ok(ReadOutput::Pdf {
            text: "Read PDF file [application/pdf]".to_owned(),
            data_base64: encode_base64(&bytes),
            filename: abs.file_name().map(|n| n.to_string_lossy().into_owned()),
        });
    }
    if let Some(mime) = image_mime(&bytes) {
        return Ok(ReadOutput::Image {
            text: format!("Read image file [{mime}]"),
            mime,
            data_base64: encode_base64(&bytes),
        });
    }

    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.split('\n').collect();
    let total = lines.len();
    let start = offset.map_or(0, |v| v.saturating_sub(1));
    let start_disp = start + 1;
    if start >= total {
        let off = offset.unwrap_or(start_disp);
        return Err(format!(
            "Offset {off} is beyond end of file ({total} lines total)"
        ));
    }

    let end = limit.map_or(total, |n| (start + n).min(total));
    let tr = truncate_head(
        &lines[start..end].join("\n"),
        DEFAULT_MAX_LINES,
        DEFAULT_MAX_BYTES,
    );
    let output = if tr.first_line_exceeds_limit {
        let sz = format_size(lines.get(start).map_or(0, |l| l.len()));
        let cap = format_size(DEFAULT_MAX_BYTES);
        format!(
            "[Line {start_disp} is {sz}, exceeds {cap} limit. Use bash: sed -n '{start_disp}p' {raw_path} | head -c {DEFAULT_MAX_BYTES}]"
        )
    } else if tr.truncated {
        let end_disp = start_disp + tr.output_lines - 1;
        let next = end_disp + 1;
        let cap = if tr.truncated_by == Some(TruncatedBy::Lines) {
            String::new()
        } else {
            format!(" ({} limit)", format_size(DEFAULT_MAX_BYTES))
        };
        format!(
            "{}\n\n[Showing lines {start_disp}-{end_disp} of {total}{cap}. Use offset={next} to continue.]",
            tr.content
        )
    } else if limit.is_some() && end < total {
        let (rem, next) = (total - end, end + 1);
        format!(
            "{}\n\n[{rem} more lines in file. Use offset={next} to continue.]",
            tr.content
        )
    } else {
        tr.content
    };
    Ok(ReadOutput::Text(output))
}
