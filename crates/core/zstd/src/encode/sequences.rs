use std::sync::OnceLock;

use crate::{
    entropy::bitstream::highbit32,
    sequence::{
        LITERAL_LENGTH_BASELINES, LITERAL_LENGTH_EXTRA_BITS, MATCH_LENGTH_BASELINES,
        MATCH_LENGTH_EXTRA_BITS, SEQ_PARTS,
    },
};

use super::fse::{self, BitWriter, CState, CTable};

#[derive(Clone, Copy, Debug)]
pub(crate) struct Sequence {
    pub(crate) literal_length: u32,
    pub(crate) match_length: u32,
    pub(crate) offset_base: u32,
}

#[derive(Clone, Copy)]
enum Table {
    Predefined,
    Rle,
    Compressed {
        norm: [i16; MATCH_LENGTH_BASELINES.len()],
        max_symbol: usize,
        table_log: u32,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Built {
    #[default]
    None,
    Predefined,
    Committed,
    Pending,
}

const fn code_table<const N: usize>(baselines: &[u32], shift: u32) -> [u8; N] {
    let mut table = [0u8; N];
    let mut v = 0;
    while v < N {
        let mut c = 0;
        while c + 1 < baselines.len() && baselines[c + 1] <= v as u32 + shift {
            c += 1;
        }
        table[v] = c as u8;
        v += 1;
    }
    table
}

static LITERAL_CODES: [u8; 64] = code_table(&LITERAL_LENGTH_BASELINES, 0);
static MATCH_CODES: [u8; 128] = code_table(&MATCH_LENGTH_BASELINES, 3);

fn predefined_ctables() -> &'static [CTable; 3] {
    static PREDEFINED: OnceLock<[CTable; 3]> = OnceLock::new();
    PREDEFINED.get_or_init(|| {
        let mut spread = Vec::new();
        core::array::from_fn(|i| {
            let p = &SEQ_PARTS[i];
            let mut t = CTable::default();
            t.build(
                p.default_dist,
                p.default_dist.len() - 1,
                p.default_log,
                &mut spread,
            );
            t
        })
    })
}

#[derive(Default)]
pub(crate) struct SequenceCoder {
    committed: [Option<Table>; 3],
    pending: [Option<Table>; 3],
    built: [Built; 3],
    codes: [Vec<u8>; 3],
    tables: [CTable; 3],
    spread: Vec<u8>,
    description: Vec<u8>,
}

impl SequenceCoder {
    pub(crate) const fn commit(&mut self) {
        let mut i = 0;
        while i < 3 {
            self.committed[i] = self.pending[i];
            if matches!(self.built[i], Built::Pending) {
                self.built[i] = Built::Committed;
            }
            i += 1;
        }
    }

    pub(crate) fn write(&mut self, out: &mut Vec<u8>, sequences: &[Sequence]) {
        self.pending = self.committed;
        let count = sequences.len();
        if count < 0x80 {
            out.push(count as u8);
        } else if count < 0x7F00 {
            out.extend_from_slice(&[((count >> 8) + 0x80) as u8, count as u8]);
        } else {
            out.push(0xFF);
            out.extend_from_slice(&((count - 0x7F00) as u16).to_le_bytes());
        }
        if count == 0 {
            return;
        }
        let mut counts = [[0u32; 64]; 3];
        for codes in &mut self.codes {
            codes.clear();
            codes.reserve(count);
        }
        let [ll_codes, of_codes, ml_codes] = &mut self.codes;
        for seq in sequences {
            let ll = LITERAL_CODES
                .get(seq.literal_length as usize)
                .copied()
                .unwrap_or_else(|| (highbit32(seq.literal_length) + 19) as u8);
            let of = highbit32(seq.offset_base) as u8;
            let ml_b = seq.match_length - 3;
            let ml = MATCH_CODES
                .get(ml_b as usize)
                .copied()
                .unwrap_or_else(|| (highbit32(ml_b) + 36) as u8);
            counts[0][usize::from(ll)] += 1;
            counts[1][usize::from(of)] += 1;
            counts[2][usize::from(ml)] += 1;
            ll_codes.push(ll);
            of_codes.push(of);
            ml_codes.push(ml);
        }
        let modes_at = out.len();
        out.push(0);
        let mut modes = 0u8;
        for i in 0..3 {
            modes |= self.choose(i, &counts[i], out) << (6 - 2 * i);
        }
        out[modes_at] = modes;
        self.encode(out, sequences);
    }

    fn choose(&mut self, i: usize, counts: &[u32; 64], out: &mut Vec<u8>) -> u8 {
        let total = self.codes[i].len();
        let max_sym = counts.iter().rposition(|&n| n > 0).unwrap_or(0);
        if counts[max_sym] as usize == total {
            out.push(max_sym as u8);
            self.tables[i].rle(max_sym as u8);
            self.pending[i] = Some(Table::Rle);
            self.built[i] = Built::Pending;
            return 1;
        }
        let part = &SEQ_PARTS[i];
        let pre = fse::cost_bits(counts, max_sym, part.default_dist, part.default_log);
        let rep = match self.committed[i] {
            Some(Table::Predefined) => pre,
            Some(Table::Compressed {
                norm,
                max_symbol: c,
                table_log,
            }) if max_sym <= c => fse::cost_bits(counts, max_sym, &norm[..=c], table_log),
            _ => None,
        };
        let reused = match (rep, pre) {
            (Some(r), Some(p)) if p < r => Some((0u8, p)),
            (Some(r), _) => Some((3u8, r)),
            (None, Some(p)) => Some((0u8, p)),
            (None, None) => None,
        };
        if total <= 16
            && let Some((mode, _)) = reused
        {
            return self.apply_reused(i, mode);
        }
        let table_log = fse::optimal_table_log(part.max_log, total, max_sym);
        let mut norm = [0i16; MATCH_LENGTH_BASELINES.len()];
        fse::normalize(&mut norm, table_log, counts, total, max_sym, total >= 2048);
        self.description.clear();
        fse::write_description(&mut self.description, &norm, max_sym, table_log);
        let comp = fse::cost_bits(counts, max_sym, &norm, table_log).unwrap()
            + (self.description.len() * 8) as f64;
        if let Some((mode, cost)) = reused
            && cost <= comp
        {
            return self.apply_reused(i, mode);
        }
        out.extend_from_slice(&self.description);
        self.tables[i].build(&norm, max_sym, table_log, &mut self.spread);
        self.pending[i] = Some(Table::Compressed {
            norm,
            max_symbol: max_sym,
            table_log,
        });
        self.built[i] = Built::Pending;
        2
    }

    fn apply_reused(&mut self, i: usize, mode: u8) -> u8 {
        if mode == 3 {
            if let Some(Table::Compressed {
                norm,
                max_symbol,
                table_log,
            }) = self.committed[i]
            {
                if self.built[i] != Built::Committed {
                    self.tables[i].build(&norm, max_symbol, table_log, &mut self.spread);
                    self.built[i] = Built::Committed;
                }
            } else {
                self.built[i] = Built::Predefined;
            }
        } else {
            self.built[i] = Built::Predefined;
            self.pending[i] = Some(Table::Predefined);
        }
        mode
    }

    fn encode(&mut self, out: &mut Vec<u8>, sequences: &[Sequence]) {
        let [ll_codes, of_codes, ml_codes] = &self.codes;
        let pre = predefined_ctables();
        let t = |i: usize| {
            if self.built[i] == Built::Predefined {
                &pre[i]
            } else {
                &self.tables[i]
            }
        };
        let (ll_t, of_t, ml_t) = (t(0), t(1), t(2));
        let last = sequences.len() - 1;
        let mut bits = BitWriter::new(out);
        let mut ml_s = CState::new(ml_t, ml_codes[last]);
        let mut of_s = CState::new(of_t, of_codes[last]);
        let mut ll_s = CState::new(ll_t, ll_codes[last]);
        add_extra(
            &mut bits,
            &sequences[last],
            ll_codes[last],
            of_codes[last],
            ml_codes[last],
        );
        for i in (0..last).rev() {
            let (ll, of, ml) = (ll_codes[i], of_codes[i], ml_codes[i]);
            of_s.encode(&mut bits, of_t, of);
            ml_s.encode(&mut bits, ml_t, ml);
            ll_s.encode(&mut bits, ll_t, ll);
            add_extra(&mut bits, &sequences[i], ll, of, ml);
        }
        ml_s.flush(&mut bits, ml_t);
        of_s.flush(&mut bits, of_t);
        ll_s.flush(&mut bits, ll_t);
        bits.close();
    }
}

#[inline]
fn add_extra(bits: &mut BitWriter<'_>, seq: &Sequence, ll: u8, of: u8, ml: u8) {
    let (li, mi) = (usize::from(ll), usize::from(ml));
    let (lb, mb) = (
        u32::from(LITERAL_LENGTH_EXTRA_BITS[li]),
        u32::from(MATCH_LENGTH_EXTRA_BITS[mi]),
    );
    let le = u64::from(seq.literal_length - LITERAL_LENGTH_BASELINES[li]);
    let me = u64::from(seq.match_length - MATCH_LENGTH_BASELINES[mi]);
    bits.add(le | (me << lb), lb + mb);
    bits.add(u64::from(seq.offset_base - (1 << of)), u32::from(of));
}
