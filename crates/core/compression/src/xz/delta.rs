use alloc::boxed::Box;

use super::stream::{Action, Code, Coder, Error, Status};

pub(crate) const MEMUSAGE_BYTES: u64 = 352;

struct DeltaCoder {
    next: Option<Coder>,
    distance: u8,
    position: u8,
    bytes: [u8; 256],
    is_encoder: bool,
}

impl DeltaCoder {
    fn new(distance: u32, next: Option<Coder>, is_encoder: bool) -> Result<Self, Error> {
        if distance < 1 || distance > 256 {
            return Err(Error::Options);
        }
        Ok(Self {
            next,
            distance: distance as u8,
            position: 0,
            bytes: [0; 256],
            is_encoder,
        })
    }

    fn transform(&mut self, buf: &mut [u8]) {
        for b in buf {
            let prev = self.bytes[self.position.wrapping_sub(self.distance) as usize];
            let orig = if self.is_encoder {
                let s = *b;
                *b = s.wrapping_sub(prev);
                s
            } else {
                *b = b.wrapping_add(prev);
                *b
            };
            self.bytes[self.position as usize] = orig;
            self.position = self.position.wrapping_add(1);
        }
    }
}

impl Code for DeltaCoder {
    fn code(
        &mut self,
        input: &[u8],
        in_pos: &mut usize,
        output: &mut [u8],
        out_pos: &mut usize,
        action: Action,
    ) -> Result<Status, Error> {
        let start = *out_pos;
        let res = match &mut self.next {
            Some(next) => next.code(input, in_pos, output, out_pos, action),
            None => {
                let n = (input.len() - *in_pos).min(output.len() - *out_pos);
                output[start..start + n].copy_from_slice(&input[*in_pos..*in_pos + n]);
                *in_pos += n;
                *out_pos += n;
                Ok(if action != Action::Run && *in_pos == input.len() {
                    Status::StreamEnd
                } else {
                    Status::Ok
                })
            }
        };
        self.transform(&mut output[start..*out_pos]);
        res
    }
}

pub(crate) const fn validate(distance: u32) -> Result<(), Error> {
    if distance < 1 || distance > 256 {
        Err(Error::Options)
    } else {
        Ok(())
    }
}

pub(crate) fn decoder(distance: u32, next: Coder) -> Result<Coder, Error> {
    Ok(Box::new(DeltaCoder::new(distance, Some(next), false)?))
}

pub(crate) fn encoder(distance: u32, next: Option<Coder>) -> Result<Coder, Error> {
    Ok(Box::new(DeltaCoder::new(distance, next, true)?))
}
