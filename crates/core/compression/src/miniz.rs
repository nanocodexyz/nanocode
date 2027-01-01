use alloc::vec::Vec;
use core::fmt;

use crate::deflate::{Deflate, DeflateConfig, DeflateFlush, DeflateStatus, Strategy};

pub const LEVEL_MAX: u8 = 10;
const CHUNK_BYTES: usize = 32 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Raw,
    Zlib,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Level(u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LevelError {
    pub level: u32,
}

impl fmt::Display for LevelError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "compression level {} is above the maximum {LEVEL_MAX}",
            self.level
        )
    }
}

impl core::error::Error for LevelError {}

impl Level {
    pub const STORED: Self = Self(0);
    pub const FAST: Self = Self(1);
    pub const DEFAULT: Self = Self(6);
    pub const BEST: Self = Self(9);

    pub const fn new(level: u32) -> Result<Self, LevelError> {
        if level > LEVEL_MAX as u32 {
            return Err(LevelError { level });
        }
        Ok(Self(level as u8))
    }

    pub const fn get(self) -> u8 {
        self.0
    }
}

pub struct Writer {
    deflate: Deflate,
    output: Vec<u8>,
}

impl Writer {
    pub fn new(level: Level, format: Format) -> Self {
        let window_bits = match format {
            Format::Raw => -15,
            Format::Zlib => 15,
        };
        let deflate = Deflate::new(DeflateConfig {
            level: i32::from(level.0.min(9)),
            window_bits,
            mem_level: 8,
            strategy: Strategy::Default,
        })
        .expect("miniz deflate configuration is valid");
        Self {
            deflate,
            output: Vec::new(),
        }
    }

    pub fn write(&mut self, data: &[u8]) {
        self.pump(data, DeflateFlush::NoFlush);
    }

    pub fn flush(&mut self) -> Vec<u8> {
        self.pump(&[], DeflateFlush::SyncFlush);
        core::mem::take(&mut self.output)
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.pump(&[], DeflateFlush::Finish);
        self.output
    }

    fn pump(&mut self, data: &[u8], flush: DeflateFlush) {
        let mut consumed = 0;
        let mut chunk = [0u8; CHUNK_BYTES];
        loop {
            let in_before = self.deflate.total_in();
            let out_before = self.deflate.total_out();
            let status = self
                .deflate
                .deflate(&data[consumed..], &mut chunk, flush)
                .expect("miniz deflate call succeeds");
            consumed += (self.deflate.total_in() - in_before) as usize;
            let written = (self.deflate.total_out() - out_before) as usize;
            self.output.extend_from_slice(&chunk[..written]);
            match status {
                DeflateStatus::StreamEnd => return,
                DeflateStatus::BufError => return,
                DeflateStatus::Ok => {
                    if consumed == data.len()
                        && written < chunk.len()
                        && flush != DeflateFlush::Finish
                    {
                        if flush == DeflateFlush::NoFlush {
                            return;
                        }
                        if written == 0 {
                            return;
                        }
                    }
                }
            }
        }
    }
}

pub fn compress(data: &[u8], level: Level, format: Format) -> Vec<u8> {
    let mut writer = Writer::new(level, format);
    writer.write(data);
    writer.finish()
}

pub fn compress_sync_flush(data: &[u8], level: Level, format: Format) -> Vec<u8> {
    let mut writer = Writer::new(level, format);
    writer.write(data);
    writer.flush()
}

pub fn compress_to_vec(data: &[u8], level: Level, format: Format) -> Vec<u8> {
    compress(data, level, format)
}
