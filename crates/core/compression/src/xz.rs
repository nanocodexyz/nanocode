#![allow(clippy::needless_range_loop, clippy::too_many_arguments)]

mod bcj;
mod check;
mod container;
mod delta;
mod filter;
mod lzma;
mod lzma_dec;
mod lzma_enc;
mod match_finder;
mod opt_parser;
mod stream;

pub use lzma_dec::lzma2_decoder_memusage;
pub use lzma_enc::LzmaState;
pub use stream::{
    Action, BcjArchitecture, Check, Error, FILTER_ID_ARM, FILTER_ID_ARM64, FILTER_ID_ARMTHUMB,
    FILTER_ID_DELTA, FILTER_ID_IA64, FILTER_ID_LZMA1, FILTER_ID_LZMA2, FILTER_ID_POWERPC,
    FILTER_ID_RISCV, FILTER_ID_SPARC, FILTER_ID_X86, Filter, LC_DEFAULT, LP_DEFAULT, LzmaOptions,
    MatchFinder, Mode, PB_DEFAULT, PRESET_DEFAULT, PRESET_EXTREME, PRESET_LEVEL_MASK, Status,
    Stream, check_is_supported,
};
