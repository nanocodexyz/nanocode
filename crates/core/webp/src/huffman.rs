use alloc::vec;
use alloc::vec::Vec;

use crate::error::WebpError;
use crate::lossless::BitReader;

const TABLE_BITS_MAX: u8 = 10;

#[derive(Clone, Copy)]
pub(crate) enum Node {
    Branch(usize),
    Leaf(u16),
    Empty,
}

pub(crate) enum HuffmanTree {
    Single(u16),
    Table {
        nodes: Vec<Node>,
        table: Vec<u32>,
        mask: u16,
    },
}

impl Default for HuffmanTree {
    fn default() -> Self {
        Self::Single(0)
    }
}

impl HuffmanTree {
    pub(crate) fn from_lengths(lengths: &[u16]) -> Result<Self, WebpError> {
        let mut hist = [0u16; 16];
        let mut count = 0usize;
        for &len in lengths.iter().filter(|&&l| l != 0) {
            hist[usize::from(len)] += 1;
            count += 1;
        }
        if count == 0 {
            return Err(WebpError::HuffmanCode);
        }
        if count == 1 {
            return Ok(Self::Single(
                lengths.iter().position(|&l| l != 0).unwrap() as u16
            ));
        }
        let max_len = hist.iter().rposition(|&c| c != 0).unwrap();
        let (mut next, mut code) = ([0u16; 16], 0u16);
        for len in 1..=max_len {
            next[len] = code;
            code = code.wrapping_add(hist[len]) << 1;
        }
        if code != 2u16 << max_len {
            return Err(WebpError::HuffmanCode);
        }
        let tbits = (max_len as u16).min(u16::from(TABLE_BITS_MAX));
        let tsize = 1usize << tbits;
        let mask = tsize as u16 - 1;
        let mut nodes = Vec::new();
        let mut table = vec![0u32; tsize];
        for (sym, &len) in lengths.iter().enumerate() {
            if len == 0 {
                continue;
            }
            let code = next[usize::from(len)];
            next[usize::from(len)] = code.wrapping_add(1);
            let rev = usize::from(code.reverse_bits() >> (16 - len));
            if len <= tbits {
                let entry = (u32::from(len) << 16) | sym as u32;
                let mut i = rev;
                while i < tsize {
                    table[i] = entry;
                    i += 1 << len;
                }
                continue;
            }
            let ti = rev & usize::from(mask);
            let mut node = match table[ti] {
                0 => {
                    table[ti] = (nodes.len() + 1) as u32;
                    nodes.push(Node::Empty);
                    nodes.len() - 1
                }
                v if v >> 16 != 0 => return Err(WebpError::HuffmanCode),
                v => (v - 1) as usize,
            };
            for depth in (0..len - tbits).rev() {
                let off = match nodes[node] {
                    Node::Empty => {
                        let off = nodes.len() - node;
                        nodes[node] = Node::Branch(off);
                        nodes.extend([Node::Empty, Node::Empty]);
                        off
                    }
                    Node::Branch(off) => off,
                    Node::Leaf(_) => return Err(WebpError::HuffmanCode),
                };
                node += off + ((usize::from(code) >> depth) & 1);
            }
            if !matches!(nodes[node], Node::Empty) {
                return Err(WebpError::HuffmanCode);
            }
            nodes[node] = Node::Leaf(sym as u16);
        }
        Ok(Self::Table { nodes, table, mask })
    }

    pub(crate) fn two_symbols(zero: u16, one: u16) -> Self {
        Self::Table {
            nodes: Vec::new(),
            table: vec![(1 << 16) | u32::from(zero), (1 << 16) | u32::from(one)],
            mask: 1,
        }
    }

    pub(crate) const fn is_single(&self) -> bool {
        matches!(self, Self::Single(_))
    }

    #[inline(always)]
    pub(crate) fn read_symbol(&self, reader: &mut BitReader<'_>) -> Result<u16, WebpError> {
        let Self::Table { nodes, table, mask } = self else {
            return Ok(match *self {
                Self::Single(s) => s,
                _ => unreachable!(),
            });
        };
        let bits = reader.peek_full() as u16;
        let entry = table[usize::from(bits & mask)];
        if entry >> 16 != 0 {
            reader.consume((entry >> 16) as u8)?;
            return Ok(entry as u16);
        }
        if entry == 0 {
            return Err(WebpError::HuffmanCode);
        }
        let (mut b, mut idx, mut depth) = (
            usize::from(bits >> TABLE_BITS_MAX),
            (entry - 1) as usize,
            TABLE_BITS_MAX,
        );
        for _ in 0..nodes.len() {
            match nodes[idx] {
                Node::Branch(off) => {
                    idx += off + (b & 1);
                    depth += 1;
                    b >>= 1;
                }
                Node::Leaf(sym) => {
                    reader.consume(depth)?;
                    return Ok(sym);
                }
                Node::Empty => return Err(WebpError::HuffmanCode),
            }
        }
        Err(WebpError::HuffmanCode)
    }
}
