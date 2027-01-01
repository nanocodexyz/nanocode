#[cfg_attr(
    not(any(target_arch = "x86_64", target_arch = "aarch64")),
    expect(clippy::missing_const_for_fn)
)]
pub fn decompress_block(block: &[u8], size: usize) -> Option<Vec<u8>> {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        let mut output = Vec::with_capacity(size);
        let written = kernel::decode(block, &mut output.spare_capacity_mut()[..size])?;
        assert!(written <= size);
        if written != size {
            return None;
        }
        unsafe { output.set_len(size) };
        Some(output)
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = (block, size);
        None
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod kernel {
    use core::mem::MaybeUninit;
    use core::ptr;

    const MATCH_MIN: usize = 4;
    const NIBBLE_MAX: usize = 0xF;
    const WILD_COPY: usize = 16;
    const OVERLAP_CHUNK: usize = 8;
    const SHORT_MATCH_MAX: usize = NIBBLE_MAX - 1 + MATCH_MIN;
    const SHORT_IN: usize = 1 + WILD_COPY + 2;
    const SHORT_OUT: usize = NIBBLE_MAX - 1 + SHORT_MATCH_MAX.next_multiple_of(OVERLAP_CHUNK);

    pub(super) fn decode(block: &[u8], output: &mut [MaybeUninit<u8>]) -> Option<usize> {
        let (input, base, size) = (
            block.as_ptr(),
            output.as_mut_ptr().cast::<u8>(),
            output.len(),
        );
        let (mut pos, mut written) = (0, 0);
        loop {
            let token = *block.get(pos)?;
            let lit_nibble = usize::from(token >> 4);
            let match_nibble = usize::from(token) & NIBBLE_MAX;
            if lit_nibble != NIBBLE_MAX
                && block.len() - pos >= SHORT_IN
                && size - written >= SHORT_OUT
            {
                unsafe {
                    ptr::copy_nonoverlapping(input.add(pos + 1), base.add(written), WILD_COPY)
                };
                pos += 1 + lit_nibble;
                written += lit_nibble;
                let offset = usize::from(u16::from_le_bytes(unsafe {
                    input.add(pos).cast::<[u8; 2]>().read_unaligned()
                }));
                pos += 2;
                if offset == 0 || offset > written {
                    return None;
                }
                if match_nibble != NIBBLE_MAX {
                    let match_bytes = match_nibble + MATCH_MIN;
                    if offset >= match_bytes {
                        unsafe {
                            ptr::copy(
                                base.add(written - offset),
                                base.add(written),
                                SHORT_MATCH_MAX,
                            )
                        };
                    } else {
                        unsafe { copy_overlapping(base, size, written, offset, match_bytes) };
                    }
                    written += match_bytes;
                    continue;
                }
                let match_bytes = read_length(block, &mut pos, match_nibble)? + MATCH_MIN;
                if match_bytes > size - written {
                    return None;
                }
                unsafe { copy_match(base, size, written, offset, match_bytes) };
                written += match_bytes;
                continue;
            }
            pos += 1;
            let lit_bytes = read_length(block, &mut pos, lit_nibble)?;
            if lit_bytes > block.len() - pos || lit_bytes > size - written {
                return None;
            }
            let wild = lit_bytes.max(1).next_multiple_of(WILD_COPY);
            if block.len() - pos >= wild && size - written >= wild {
                for copied in (0..lit_bytes).step_by(WILD_COPY) {
                    unsafe {
                        ptr::copy_nonoverlapping(
                            input.add(pos + copied),
                            base.add(written + copied),
                            WILD_COPY,
                        )
                    };
                }
            } else {
                unsafe { ptr::copy_nonoverlapping(input.add(pos), base.add(written), lit_bytes) };
            }
            written += lit_bytes;
            pos += lit_bytes;
            if pos == block.len() {
                return Some(written);
            }
            if block.len() - pos < 2 {
                return None;
            }
            let offset = usize::from(u16::from_le_bytes([block[pos], block[pos + 1]]));
            pos += 2;
            if offset == 0 || offset > written {
                return None;
            }
            let match_bytes = read_length(block, &mut pos, match_nibble)? + MATCH_MIN;
            if match_bytes > size - written {
                return None;
            }
            unsafe { copy_match(base, size, written, offset, match_bytes) };
            written += match_bytes;
        }
    }

    fn read_length(block: &[u8], pos: &mut usize, nibble: usize) -> Option<usize> {
        let mut length = nibble;
        if nibble != NIBBLE_MAX {
            return Some(length);
        }
        loop {
            let byte = usize::from(*block.get(*pos)?);
            *pos += 1;
            length = length.checked_add(byte)?;
            if byte != 0xFF {
                return Some(length);
            }
        }
    }

    #[inline(always)]
    unsafe fn copy_match(
        base: *mut u8,
        size: usize,
        written: usize,
        offset: usize,
        match_bytes: usize,
    ) {
        assert!(offset > 0 && offset <= written && match_bytes <= size - written);
        let source = written - offset;
        if offset >= WILD_COPY && size - written >= match_bytes.next_multiple_of(WILD_COPY) {
            for copied in (0..match_bytes).step_by(WILD_COPY) {
                unsafe {
                    ptr::copy_nonoverlapping(
                        base.add(source + copied),
                        base.add(written + copied),
                        WILD_COPY,
                    )
                };
            }
        } else if offset >= match_bytes {
            unsafe { ptr::copy_nonoverlapping(base.add(source), base.add(written), match_bytes) };
        } else if size - written >= match_bytes.next_multiple_of(OVERLAP_CHUNK) {
            unsafe { copy_overlapping(base, size, written, offset, match_bytes) };
        } else {
            for index in written..written + match_bytes {
                unsafe { base.add(index).write(base.add(index - offset).read()) };
            }
        }
    }

    unsafe fn copy_overlapping(
        base: *mut u8,
        size: usize,
        written: usize,
        offset: usize,
        match_bytes: usize,
    ) {
        assert!(
            offset > 0
                && offset <= written
                && offset < match_bytes
                && match_bytes.next_multiple_of(OVERLAP_CHUNK) <= size - written
        );
        let (mut copied, mut distance) = (0, offset);
        if offset < OVERLAP_CHUNK {
            for i in 0..OVERLAP_CHUNK {
                unsafe {
                    base.add(written + i)
                        .write(base.add(written - offset + (i % offset)).read())
                };
            }
            copied = OVERLAP_CHUNK;
            distance = offset * OVERLAP_CHUNK.div_ceil(offset);
        }
        while copied < match_bytes {
            unsafe {
                ptr::copy_nonoverlapping(
                    base.add(written + copied - distance),
                    base.add(written + copied),
                    OVERLAP_CHUNK,
                );
            }
            copied += OVERLAP_CHUNK;
        }
    }
}
