use nanocode_compression::{
    deflate::{Deflate, DeflateConfig, DeflateFlush, DeflateStatus, Strategy},
    inflate::{InflateStatus, inflate_all},
};

const LENGTH_BYTES: usize = size_of::<u64>();
const RAW_WINDOW_BITS: i32 = -15;

pub(crate) fn pack(image: &[u8]) -> Result<Vec<u8>, String> {
    let mut deflate = Deflate::new(DeflateConfig {
        level: 9,
        window_bits: RAW_WINDOW_BITS,
        mem_level: 9,
        strategy: Strategy::Default,
    })
    .map_err(|e| e.as_str().to_owned())?;
    let mut packed = (image.len() as u64).to_le_bytes().to_vec();
    let mut chunk = vec![0; image.len()];
    loop {
        let fed = usize::try_from(deflate.total_in()).map_err(|e| e.to_string())?;
        let before = deflate.total_out();
        let status = deflate
            .deflate(&image[fed..], &mut chunk, DeflateFlush::Finish)
            .map_err(|e| e.as_str().to_owned())?;
        let produced = usize::try_from(deflate.total_out() - before).map_err(|e| e.to_string())?;
        packed.extend_from_slice(&chunk[..produced]);
        if status == DeflateStatus::StreamEnd {
            return Ok(packed);
        }
        if produced == 0 && deflate.total_in() == fed as u64 {
            return Err("the Code Mode image does not deflate".to_owned());
        }
    }
}

pub(crate) fn unpack(packed: &[u8]) -> Result<Vec<u8>, String> {
    let Some((length, compressed)) = packed.split_first_chunk::<LENGTH_BYTES>() else {
        return Err("the packed Code Mode image has no length".to_owned());
    };
    let raw = u64::from_le_bytes(*length);
    let len = usize::try_from(raw).map_err(|e| format!("a {raw}-byte Code Mode image: {e}"))?;
    match inflate_all(RAW_WINDOW_BITS, compressed, len) {
        Ok((InflateStatus::StreamEnd, image)) if image.len() == len => Ok(image),
        Ok((_, image)) => Err(format!(
            "the packed Code Mode image inflates to {} of its {len} bytes",
            image.len()
        )),
        Err(e) => Err(e.as_str().to_owned()),
    }
}
