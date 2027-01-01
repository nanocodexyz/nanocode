use crate::frame::Format;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecoderOptions {
    pub max_window_size: Option<u64>,
    pub max_output_size: Option<usize>,
    pub verify_checksum: bool,
    pub single_frame: bool,
    pub format: Format,
}

impl DecoderOptions {
    pub const DEFAULT_MAX_WINDOW_SIZE: u64 = 1 << 27;
}

impl Default for DecoderOptions {
    fn default() -> Self {
        Self {
            max_window_size: Some(Self::DEFAULT_MAX_WINDOW_SIZE),
            max_output_size: None,
            verify_checksum: true,
            single_frame: false,
            format: Format::Zstd1,
        }
    }
}
