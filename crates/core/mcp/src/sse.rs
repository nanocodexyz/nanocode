use std::fmt;

const BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Event {
    pub event: Option<String>,
    pub data: Option<String>,
    pub id: Option<String>,
    pub retry: Option<u64>,
}

impl Event {
    #[must_use]
    pub fn is_message(&self) -> bool {
        matches!(self.event.as_deref(), None | Some("" | "message"))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventTooLarge {
    pub max_size: usize,
}

impl fmt::Display for EventTooLarge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "SSE event exceeded the maximum size of {} bytes",
            self.max_size
        )
    }
}

impl std::error::Error for EventTooLarge {}

pub struct Parser {
    max_event_size: usize,
    line: Vec<u8>,
    retained_size: usize,
    previous_was_cr: bool,
    bom: Option<usize>,
    current: Option<Event>,
}

impl Parser {
    #[must_use]
    pub const fn new(max_event_size: usize) -> Self {
        Self {
            max_event_size,
            line: Vec::new(),
            retained_size: 0,
            previous_was_cr: false,
            bom: Some(0),
            current: None,
        }
    }

    pub fn feed(&mut self, chunk: &[u8], events: &mut Vec<Event>) -> Result<(), EventTooLarge> {
        let mut offset = 0;
        while offset < chunk.len()
            && let Some(matched) = self.bom
        {
            let byte = chunk[offset];
            offset += 1;
            if byte == BOM[matched] {
                self.bom = (matched + 1 < BOM.len()).then_some(matched + 1);
                continue;
            }
            self.flush_bom(matched, events)?;
            self.push_byte(byte, events)?;
        }
        while offset < chunk.len() {
            if std::mem::take(&mut self.previous_was_cr) && chunk[offset] == b'\n' {
                offset += 1;
                continue;
            }
            let remaining = &chunk[offset..];
            let available = self
                .max_event_size
                .saturating_sub(self.retained_size.saturating_add(self.line.len()));
            let scan = &remaining[..remaining.len().min(available.saturating_add(1))];
            let length = memchr::memchr2(b'\r', b'\n', scan).unwrap_or(scan.len());
            if length > available {
                self.line
                    .extend_from_slice(&remaining[..available.saturating_add(1)]);
                return self.check_limit();
            }
            self.line.extend_from_slice(&remaining[..length]);
            offset += length;
            if offset < chunk.len() {
                self.push_byte(chunk[offset], events)?;
                offset += 1;
            }
        }
        Ok(())
    }

    pub fn finish(&mut self, events: &mut Vec<Event>) -> Result<(), EventTooLarge> {
        if let Some(matched) = self.bom {
            self.flush_bom(matched, events)?;
        }
        if !self.line.is_empty() {
            self.finish_line(events)?;
        }
        Ok(())
    }

    fn flush_bom(&mut self, matched: usize, events: &mut Vec<Event>) -> Result<(), EventTooLarge> {
        self.bom = None;
        for &prefix in &BOM[..matched] {
            self.push_byte(prefix, events)?;
        }
        Ok(())
    }

    fn push_byte(&mut self, byte: u8, events: &mut Vec<Event>) -> Result<(), EventTooLarge> {
        if std::mem::take(&mut self.previous_was_cr) && byte == b'\n' {
            return Ok(());
        }
        match byte {
            b'\r' => {
                self.finish_line(events)?;
                self.previous_was_cr = true;
            }
            b'\n' => self.finish_line(events)?,
            _ => {
                self.line.push(byte);
                self.check_limit()?;
            }
        }
        Ok(())
    }

    const fn check_limit(&self) -> Result<(), EventTooLarge> {
        if self.retained_size.saturating_add(self.line.len()) > self.max_event_size {
            Err(EventTooLarge {
                max_size: self.max_event_size,
            })
        } else {
            Ok(())
        }
    }

    fn finish_line(&mut self, events: &mut Vec<Event>) -> Result<(), EventTooLarge> {
        let mut line = std::mem::take(&mut self.line);
        let result = self.process_line(&line, events);
        line.clear();
        self.line = line;
        result
    }

    fn process_line(&mut self, line: &[u8], events: &mut Vec<Event>) -> Result<(), EventTooLarge> {
        if line.is_empty() {
            self.retained_size = 0;
            if let Some(event) = self.current.take() {
                events.push(event);
            }
            return Ok(());
        }
        if line[0] == b':' {
            return Ok(());
        }
        self.retained_size = self
            .retained_size
            .saturating_add(line.len())
            .saturating_add(1);
        self.check_limit()?;
        let line = String::from_utf8_lossy(line);
        let (field, value) = line.split_once(':').map_or((line.as_ref(), ""), |(f, v)| {
            (f, v.strip_prefix(' ').unwrap_or(v))
        });
        match field {
            "data" => match &mut self.current.get_or_insert_default().data {
                Some(data) => {
                    data.push('\n');
                    data.push_str(value);
                }
                data @ None => *data = Some(value.to_owned()),
            },
            "event" => self.current.get_or_insert_default().event = Some(value.to_owned()),
            "id" if !value.contains('\0') => {
                self.current.get_or_insert_default().id = Some(value.to_owned());
            }
            "retry" if let Ok(retry) = value.parse::<u64>() => {
                self.current.get_or_insert_default().retry = Some(retry);
            }
            _ => {}
        }
        Ok(())
    }
}
