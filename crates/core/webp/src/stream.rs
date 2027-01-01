use crate::error::WebpError;

pub(crate) struct Cursor<'a> {
    data: &'a [u8],
    position: u64,
}

impl<'a> Cursor<'a> {
    pub(crate) const fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    pub(crate) const fn position(&self) -> u64 {
        self.position
    }

    pub(crate) const fn seek(&mut self, position: u64) {
        self.position = position;
    }

    pub(crate) fn seek_relative(&mut self, offset: i64) -> Result<(), WebpError> {
        self.position = self
            .position
            .checked_add_signed(offset)
            .ok_or(WebpError::SeekBeforeStart)?;
        Ok(())
    }

    pub(crate) fn read(&mut self, count: usize) -> Result<&'a [u8], WebpError> {
        if count == 0 {
            return Ok(&[]);
        }
        let rem = self.remaining();
        if rem.len() < count {
            return Err(WebpError::Truncated);
        }
        self.position += count as u64;
        Ok(&rem[..count])
    }

    pub(crate) fn read_array<const N: usize>(&mut self) -> Result<[u8; N], WebpError> {
        Ok(self.read(N)?.try_into().unwrap())
    }

    pub(crate) fn read_u8(&mut self) -> Result<u8, WebpError> {
        Ok(self.read_array::<1>()?[0])
    }

    pub(crate) fn read_u16(&mut self) -> Result<u16, WebpError> {
        Ok(u16::from_le_bytes(self.read_array::<2>()?))
    }

    pub(crate) fn read_u24(&mut self) -> Result<u32, WebpError> {
        let [a, b, c] = self.read_array::<3>()?;
        Ok(u32::from(a) | (u32::from(b) << 8) | (u32::from(c) << 16))
    }

    pub(crate) fn read_u32(&mut self) -> Result<u32, WebpError> {
        Ok(u32::from_le_bytes(self.read_array::<4>()?))
    }

    pub(crate) fn remaining(&self) -> &'a [u8] {
        match usize::try_from(self.position) {
            Ok(pos) if pos < self.data.len() => &self.data[pos..],
            _ => &[],
        }
    }

    pub(crate) fn take(&self, count: u64) -> &'a [u8] {
        let rem = self.remaining();
        match usize::try_from(count) {
            Ok(n) if n < rem.len() => &rem[..n],
            _ => rem,
        }
    }

    pub(crate) fn range(&mut self, start: u64, end: u64) -> &'a [u8] {
        self.seek(start);
        self.take(end - start)
    }
}
