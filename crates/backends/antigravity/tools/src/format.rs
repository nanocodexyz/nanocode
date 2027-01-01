use crate::sim::{Mutation, mutated};
use serde_json::Value;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const TRUNCATE_LIMIT: usize = 10_240;
const KEEP: usize = TRUNCATE_LIMIT / 2;

pub const REMINDER: &str = "Reminder: work efficiently. In this turn, issue in parallel every independent search, read and edit or write you need next. Never one call per turn; never repeat a search or re-read content you already know that hasn't changed. Working efficiently never means skipping checks to save turns; verify in one command after your last edit and don't re-run passing tests or diffs without new edits.";

const SYSTEM_LEAD: &str = "The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by the system as important information to pay attention to.";

pub fn system_message(text: &str) -> String {
    format!("{SYSTEM_LEAD}\n\n<SYSTEM_MESSAGE>\n{text}\n</SYSTEM_MESSAGE>")
}

pub fn with_header(created: SystemTime, completed: SystemTime, body: &str) -> String {
    format!(
        "Created At: {}\nCompleted At: {}\n{body}",
        timestamp(created),
        timestamp(completed)
    )
}

pub fn truncate_output(full: &str, file: &str) -> String {
    truncate(full, Some(file))
}

pub fn truncate(full: &str, file: Option<&str>) -> String {
    if full.len() <= TRUNCATE_LIMIT {
        full.to_owned()
    } else {
        cut_middle(full, full, full.len() as u64, file)
    }
}

#[derive(Clone, Default)]
pub(crate) struct Preview {
    head: String,
    tail: String,
    total: u64,
}

impl Preview {
    pub(crate) const fn is_empty(&self) -> bool {
        self.total == 0
    }

    pub(crate) fn push(&mut self, mut chunk: &str) {
        self.total += chunk.len() as u64;
        if mutated(Mutation::OutputKept) {
            self.head.push_str(chunk);
            return;
        }
        if self.tail.is_empty() {
            let (h, rest) =
                chunk.split_at(chunk.floor_char_boundary(KEEP.saturating_sub(self.head.len())));
            self.head.push_str(h);
            chunk = rest;
        }
        if chunk.len() > 2 * KEEP {
            self.tail.clear();
            chunk = &chunk[chunk.ceil_char_boundary(chunk.len() - KEEP)..];
        }
        self.tail.push_str(chunk);
        if self.tail.len() > 2 * KEEP {
            let from = self.tail.ceil_char_boundary(self.tail.len() - KEEP);
            self.tail.drain(..from);
        }
    }

    pub(crate) fn render(&self, file: Option<&str>) -> String {
        if mutated(Mutation::OutputKept) {
            return self.head.clone();
        }
        if self.total <= TRUNCATE_LIMIT as u64 {
            return format!("{}{}", self.head, self.tail);
        }
        cut_middle(&self.head, &self.tail, self.total, file)
    }
}

fn cut_middle(head: &str, tail: &str, total: u64, file: Option<&str>) -> String {
    let saved = file.map_or_else(String::new, |f| {
        format!(" You can find the full output in a file at file://{f}.")
    });
    let prefix = format!(
        "The tool's output was truncated due to being too long.{saved}\n\nHere is a preview with the middle of the output truncated:\n"
    );
    let (mut half, mut marker) = (0, String::new());
    for _ in 0..3 {
        let cut = total.saturating_sub((half * 2) as u64);
        marker = format!("\n<truncated {cut} of {total} bytes from the middle of the output>\n");
        half = TRUNCATE_LIMIT.saturating_sub(prefix.len() + marker.len()) / 2;
    }
    let h = head.floor_char_boundary(half);
    let t = tail.ceil_char_boundary(tail.len() - half);
    format!("{prefix}{}{marker}{}", &head[..h], &tail[t..])
}

fn unix_secs(at: SystemTime) -> i64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

pub fn timestamp(at: SystemTime) -> String {
    civil(unix_secs(at), 0)
}

pub fn local_timestamp(at: SystemTime) -> String {
    civil(
        unix_secs(at),
        i64::from(nanocode_platform::utc_offset_seconds(at)),
    )
}

const fn civil_date(days: i64) -> (i64, i64, i64) {
    let s = days + 719_468;
    let (era, oe) = (s.div_euclid(146_097), s.rem_euclid(146_097));
    let yoe = (oe - oe / 1_460 + oe / 36_524 - oe / 146_096) / 365;
    let doy = oe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + if m <= 2 { 1 } else { 0 }, m, d)
}

fn civil(seconds: i64, offset: i64) -> String {
    let local = seconds + offset;
    let (y, m, d) = civil_date(local.div_euclid(86_400));
    let day = local.rem_euclid(86_400);
    let zone = if offset == 0 {
        "Z".to_owned()
    } else {
        let sign = if offset < 0 { '-' } else { '+' };
        let mins = offset.abs() / 60;
        format!("{sign}{:02}:{:02}", mins / 60, mins % 60)
    };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}{zone}",
        day / 3600,
        day / 60 % 60,
        day % 60
    )
}

pub(crate) fn go_json(value: &Value) -> String {
    serde_json::to_string(value)
        .unwrap_or_default()
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
}

pub(crate) fn duration_label(secs: u64) -> String {
    let s: String = [(secs / 3600, "h"), (secs / 60 % 60, "m"), (secs % 60, "s")]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, u)| format!("{n}{u}"))
        .collect();
    if s.is_empty() { "0s".to_owned() } else { s }
}

pub fn validate(declaration: &str, args: &Value) -> Result<(), String> {
    let Ok(decl) = serde_json::from_str::<Value>(declaration) else {
        return Ok(());
    };
    let params = &decl["parameters"];
    let empty = serde_json::Map::new();
    let props = params["properties"].as_object().unwrap_or(&empty);
    let given = args.as_object().unwrap_or(&empty);
    let missing: Vec<_> = params["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|n| !given.contains_key(*n))
        .collect();
    let mut extra: Vec<_> = given
        .keys()
        .map(String::as_str)
        .filter(|n| !props.contains_key(*n))
        .collect();
    extra.sort_unstable();
    let quoted = |ns: &[&str]| {
        ns.iter()
            .map(|n| format!("'{n}'"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut lines = Vec::new();
    if !missing.is_empty() {
        let noun = if missing.len() == 1 {
            "property"
        } else {
            "properties"
        };
        lines.push(format!("- missing {noun} {}", quoted(&missing)));
    }
    if !extra.is_empty() {
        lines.push(format!(
            "- additional properties {} not allowed",
            quoted(&extra)
        ));
    }
    for (name, val) in given {
        if let Some(kind) = props.get(name).and_then(|s| s["type"].as_str()) {
            let ok = match kind {
                "STRING" => val.is_string(),
                "INTEGER" => val.as_f64().is_some_and(|n| n.fract() == 0.0),
                "NUMBER" => val.is_number(),
                "BOOLEAN" => val.is_boolean(),
                "ARRAY" => val.is_array(),
                "OBJECT" => val.is_object(),
                _ => true,
            };
            if !ok {
                let got = match val {
                    Value::Null => "null",
                    Value::Bool(_) => "boolean",
                    Value::Number(_) => "number",
                    Value::String(_) => "string",
                    Value::Array(_) => "array",
                    Value::Object(_) => "object",
                };
                lines.push(format!(
                    "- at '/{name}': got {got}, want {}",
                    kind.to_lowercase()
                ));
            }
        }
    }
    if lines.is_empty() {
        Ok(())
    } else {
        Err(format!("invalid arguments:\n{}", lines.join("\n")))
    }
}

pub(crate) struct Cron {
    fields: [Vec<bool>; 5],
    expression: String,
}

const CRON_RANGES: [(u32, u32); 5] = [(0, 59), (0, 23), (1, 31), (1, 12), (0, 6)];

impl Cron {
    pub(crate) fn parse(expr: &str) -> Result<Self, String> {
        let parts: Vec<_> = expr.split_whitespace().collect();
        if parts.len() != 5 {
            return Err(format!(
                "invalid cron expression {expr:?}: expected 5 fields"
            ));
        }
        let mut fields: [Vec<bool>; 5] = Default::default();
        for (i, part) in parts.iter().enumerate() {
            fields[i] = cron_field(part, CRON_RANGES[i])
                .ok_or_else(|| format!("invalid cron expression {expr:?}"))?;
        }
        Ok(Self {
            fields,
            expression: expr.to_owned(),
        })
    }

    pub(crate) fn label(&self) -> String {
        let parts: Vec<_> = self.expression.split_whitespace().collect();
        if parts[1..].iter().all(|p| *p == "*") {
            if parts[0] == "*" {
                return "every minute".to_owned();
            }
            if let Some(step) = parts[0].strip_prefix("*/") {
                return format!("every {step} minutes");
            }
        }
        self.expression.clone()
    }

    pub(crate) fn next_after(&self, now: SystemTime) -> Option<Duration> {
        let offset = i64::from(nanocode_platform::utc_offset_seconds(now));
        let unix = i64::try_from(now.duration_since(UNIX_EPOCH).ok()?.as_secs()).ok()?;
        let first = (unix + offset).div_euclid(60) + 1;
        let minute = (first..first + 366 * 24 * 60).find(|&m| {
            let (days, of_day) = (m.div_euclid(1440), m.rem_euclid(1440));
            let (_, month, date) = civil_date(days);
            let vals = [
                of_day % 60,
                of_day / 60,
                date,
                month,
                (days + 4).rem_euclid(7),
            ];
            vals.iter().enumerate().all(|(i, v)| {
                usize::try_from(*v)
                    .ok()
                    .and_then(|idx| self.fields[i].get(idx))
                    .copied()
                    .unwrap_or(false)
            })
        })?;
        Some(Duration::from_secs(
            u64::try_from(minute * 60 - offset - unix).ok()?,
        ))
    }
}

fn cron_field(text: &str, (low, high): (u32, u32)) -> Option<Vec<bool>> {
    let mut set = vec![false; usize::try_from(high).ok()? + 1];
    for item in text.split(',') {
        let (range, step) = match item.split_once('/') {
            Some((r, s)) => (r, s.parse::<u32>().ok().filter(|s| *s > 0)?),
            None => (item, 1),
        };
        let (start, end) = match range {
            "*" => (low, high),
            _ => match range.split_once('-') {
                Some((a, b)) => (a.parse().ok()?, b.parse().ok()?),
                None => {
                    let v = range.parse().ok()?;
                    (v, if item.contains('/') { high } else { v })
                }
            },
        };
        if start < low || end > high || start > end {
            return None;
        }
        for v in (start..=end).step_by(usize::try_from(step).ok()?) {
            set[usize::try_from(v).ok()?] = true;
        }
    }
    Some(set)
}
