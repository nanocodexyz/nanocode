use crate::error::{Error, Result};

pub(crate) fn try_reserve(buf: &mut Vec<u8>, additional: usize) -> Result<()> {
    buf.try_reserve(additional)
        .map_err(|_| Error::OutputSizeOverflow)
}
