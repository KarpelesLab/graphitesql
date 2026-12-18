//! Raw DEFLATE decompression (RFC 1951) with zlib's validity rules
//! (`inflate_table`'s over-subscribed / incomplete code checks, "invalid
//! distance too far back", ...), and the zlib-format `uncompress()`.

use alloc::vec::Vec;

use super::checksum::adler32;
use super::{Z_BUF_ERROR, Z_DATA_ERROR, Z_OK};

const MAXBITS: usize = 15;
const FAST_BITS: u32 = 10;

const LBASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEXT: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DBASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DEXT: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
const CL_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// Why decoding stopped early.
enum Stop {
    /// Malformed stream (`Z_DATA_ERROR`).
    Data,
    /// The input ran out before the final block ended.
    Input,
    /// The output limit was reached before the final block ended.
    Output,
}

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u64,
    cnt: u32,
}

impl Bits<'_> {
    #[inline]
    fn refill(&mut self) {
        while self.cnt <= 56 {
            if self.pos < self.data.len() {
                self.buf |= (self.data[self.pos] as u64) << self.cnt;
                self.pos += 1;
                self.cnt += 8;
            } else {
                break;
            }
        }
    }

    #[inline]
    fn need(&mut self, n: u32) -> Result<(), Stop> {
        if self.cnt < n {
            self.refill();
            if self.cnt < n {
                return Err(Stop::Input);
            }
        }
        Ok(())
    }

    #[inline]
    fn take(&mut self, n: u32) -> Result<u32, Stop> {
        if n == 0 {
            return Ok(0);
        }
        self.need(n)?;
        let v = (self.buf & ((1u64 << n) - 1)) as u32;
        self.buf >>= n;
        self.cnt -= n;
        Ok(v)
    }

    #[inline]
    fn drop_bits(&mut self, n: u32) {
        self.buf >>= n;
        self.cnt -= n;
    }
}

/// A canonical Huffman decoder: a `FAST_BITS` lookup table plus the
/// count / symbol arrays for longer codes.
struct Huffman {
    /// (symbol << 4) | length, 0 for "no short code".
    fast: Vec<u16>,
    count: [u16; MAXBITS + 1],
    symbol: Vec<u16>,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Codes,
    Lens,
    Dists,
}

impl Huffman {
    /// Build from code lengths with `inflate_table`'s rules.
    fn new(lengths: &[u8], kind: Kind) -> Result<Huffman, Stop> {
        let mut count = [0u16; MAXBITS + 1];
        for &l in lengths {
            count[l as usize] += 1;
        }
        let max = (1..=MAXBITS).rev().find(|&b| count[b] != 0).unwrap_or(0);
        let mut h = Huffman {
            fast: alloc::vec![0u16; 1 << FAST_BITS],
            count,
            symbol: Vec::new(),
        };
        if max == 0 {
            // No codes at all: every lookup fails (zlib's invalid-code table).
            h.count[0] = 0;
            return Ok(h);
        }
        let mut left: i32 = 1;
        for &c in &count[1..=MAXBITS] {
            left <<= 1;
            left -= c as i32;
            if left < 0 {
                return Err(Stop::Data); // over-subscribed
            }
        }
        if left > 0 && (kind == Kind::Codes || max != 1) {
            return Err(Stop::Data); // incomplete set
        }
        let mut offs = [0u16; MAXBITS + 2];
        for len in 1..=MAXBITS {
            offs[len + 1] = offs[len] + count[len];
        }
        h.symbol = alloc::vec![0u16; lengths.len()];
        for (sym, &l) in lengths.iter().enumerate() {
            if l != 0 {
                h.symbol[offs[l as usize] as usize] = sym as u16;
                offs[l as usize] += 1;
            }
        }
        // Fill the fast table: walk codes in canonical order.
        let mut code: u32 = 0;
        let mut idx = 0usize;
        for (len, &c) in count.iter().enumerate().skip(1) {
            for _ in 0..c {
                if len as u32 <= FAST_BITS {
                    let sym = h.symbol[idx];
                    // Reverse `len` bits of `code`.
                    let mut rev = 0u32;
                    for b in 0..len {
                        rev |= ((code >> b) & 1) << (len - 1 - b);
                    }
                    let step = 1u32 << len;
                    let mut i = rev;
                    while i < (1 << FAST_BITS) {
                        h.fast[i as usize] = (sym << 4) | len as u16;
                        i += step;
                    }
                }
                code += 1;
                idx += 1;
            }
            code <<= 1;
        }
        Ok(h)
    }

    #[inline]
    fn decode(&self, b: &mut Bits<'_>) -> Result<usize, Stop> {
        if b.cnt < MAXBITS as u32 {
            b.refill();
        }
        let e = self.fast[(b.buf & ((1 << FAST_BITS) - 1)) as usize];
        if e != 0 {
            let len = (e & 15) as u32;
            if len > b.cnt {
                return Err(Stop::Input);
            }
            b.drop_bits(len);
            return Ok((e >> 4) as usize);
        }
        // Slow path: canonical decode bit by bit (puff's decode()).
        let mut code: i32 = 0;
        let mut first: i32 = 0;
        let mut index: i32 = 0;
        for len in 1..=MAXBITS {
            if len as u32 > b.cnt {
                return Err(Stop::Input);
            }
            code |= ((b.buf >> (len - 1)) & 1) as i32;
            let count = self.count[len] as i32;
            if code - count < first {
                b.drop_bits(len as u32);
                return Ok(self.symbol[(index + (code - first)) as usize] as usize);
            }
            index += count;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        Err(Stop::Data)
    }
}

fn fixed_tables() -> (Huffman, Huffman) {
    let mut l = [0u8; 288];
    for (i, x) in l.iter_mut().enumerate() {
        *x = match i {
            0..=143 => 8,
            144..=255 => 9,
            256..=279 => 7,
            _ => 8,
        };
    }
    let d = [5u8; 32]; // zlib builds all 32 (30 and 31 are invalid)
    // The fixed tables are complete, so construction cannot fail.
    let lt = Huffman::new(&l, Kind::Lens)
        .ok()
        .unwrap_or_else(|| unreachable!());
    let dt = Huffman::new(&d, Kind::Dists)
        .ok()
        .unwrap_or_else(|| unreachable!());
    (lt, dt)
}

fn codes(
    b: &mut Bits<'_>,
    out: &mut Vec<u8>,
    max_out: usize,
    lt: &Huffman,
    dt: &Huffman,
) -> Result<(), Stop> {
    loop {
        let sym = lt.decode(b)?;
        if sym < 256 {
            if out.len() >= max_out {
                return Err(Stop::Output);
            }
            out.push(sym as u8);
        } else if sym == 256 {
            return Ok(());
        } else {
            let sym = sym - 257;
            if sym >= 29 {
                return Err(Stop::Data); // invalid literal/length code
            }
            let len = LBASE[sym] as usize + b.take(LEXT[sym] as u32)? as usize;
            let ds = dt.decode(b)?;
            if ds >= 30 {
                return Err(Stop::Data); // invalid distance code
            }
            let dist = DBASE[ds] as usize + b.take(DEXT[ds] as u32)? as usize;
            if dist > out.len() {
                return Err(Stop::Data); // invalid distance too far back
            }
            let start = out.len() - dist;
            let room = max_out - out.len();
            let n = len.min(room);
            if dist >= n {
                out.extend_from_within(start..start + n);
            } else {
                for i in 0..n {
                    let c = out[start + i];
                    out.push(c);
                }
            }
            if n < len {
                return Err(Stop::Output);
            }
        }
    }
}

/// Decode a whole raw stream from `b` into `out` (at most `max_out` bytes).
fn inflate_stream(b: &mut Bits<'_>, out: &mut Vec<u8>, max_out: usize) -> Result<(), Stop> {
    let mut fixed: Option<(Huffman, Huffman)> = None;
    loop {
        let last = b.take(1)?;
        let typ = b.take(2)?;
        match typ {
            0 => {
                // Stored: discard to a byte boundary.
                let r = b.cnt % 8;
                b.drop_bits(r);
                let len = b.take(16)?;
                let nlen = b.take(16)?;
                if len != (!nlen & 0xffff) {
                    return Err(Stop::Data); // invalid stored block lengths
                }
                let mut len = len as usize;
                // Drain bytes still in the bit buffer, then copy directly.
                while len > 0 && b.cnt >= 8 {
                    if out.len() >= max_out {
                        return Err(Stop::Output);
                    }
                    out.push(b.take(8)? as u8);
                    len -= 1;
                }
                if len > 0 {
                    let avail = b.data.len() - b.pos;
                    let n = len.min(avail).min(max_out - out.len());
                    out.extend_from_slice(&b.data[b.pos..b.pos + n]);
                    b.pos += n;
                    if n < len {
                        return Err(if out.len() >= max_out {
                            Stop::Output
                        } else {
                            Stop::Input
                        });
                    }
                }
            }
            1 => {
                let (lt, dt) = fixed.get_or_insert_with(fixed_tables);
                codes(b, out, max_out, lt, dt)?;
            }
            2 => {
                let nlen = b.take(5)? as usize + 257;
                let ndist = b.take(5)? as usize + 1;
                let ncode = b.take(4)? as usize + 4;
                if nlen > 286 || ndist > 30 {
                    return Err(Stop::Data); // too many length or distance symbols
                }
                let mut cl = [0u8; 19];
                for &i in &CL_ORDER[..ncode] {
                    cl[i] = b.take(3)? as u8;
                }
                let clh = Huffman::new(&cl, Kind::Codes)?;
                let mut lens = [0u8; 286 + 30];
                let mut i = 0;
                while i < nlen + ndist {
                    let sym = clh.decode(b)?;
                    if sym < 16 {
                        lens[i] = sym as u8;
                        i += 1;
                    } else {
                        let (val, rep) = match sym {
                            16 => {
                                if i == 0 {
                                    return Err(Stop::Data); // invalid bit length repeat
                                }
                                (lens[i - 1], 3 + b.take(2)? as usize)
                            }
                            17 => (0, 3 + b.take(3)? as usize),
                            _ => (0, 11 + b.take(7)? as usize),
                        };
                        if i + rep > nlen + ndist {
                            return Err(Stop::Data); // invalid bit length repeat
                        }
                        lens[i..i + rep].fill(val);
                        i += rep;
                    }
                }
                if lens[256] == 0 {
                    return Err(Stop::Data); // invalid code -- missing end-of-block
                }
                let lt = Huffman::new(&lens[..nlen], Kind::Lens)?;
                let dt = Huffman::new(&lens[nlen..nlen + ndist], Kind::Dists)?;
                codes(b, out, max_out, &lt, &dt)?;
            }
            _ => return Err(Stop::Data), // invalid block type
        }
        if last == 1 {
            return Ok(());
        }
    }
}

/// Decompress a raw DEFLATE stream like zlib's `inflateInit2(-15)` + one
/// `inflate(Z_NO_FLUSH)` into a `max_out`-byte buffer: `Ok(output)` when the
/// stream ends (`Z_STREAM_END`), else `Err` with the code `inflate()` returns
/// (`Z_DATA_ERROR` for a malformed stream, `Z_OK` when the input or the
/// output ran out first, `Z_BUF_ERROR` when no progress was possible).
pub fn inflate_raw(data: &[u8], max_out: usize) -> Result<Vec<u8>, i32> {
    let mut b = Bits {
        data,
        pos: 0,
        buf: 0,
        cnt: 0,
    };
    let mut out = Vec::with_capacity(max_out.min(1 << 24));
    match inflate_stream(&mut b, &mut out, max_out) {
        Ok(()) => Ok(out),
        Err(Stop::Data) => Err(Z_DATA_ERROR),
        Err(_) if data.is_empty() || (max_out == 0 && out.is_empty() && b.pos == 0) => {
            Err(Z_BUF_ERROR)
        }
        Err(_) => Err(Z_OK),
    }
}

/// Decompress zlib-format data (RFC 1950) like zlib's `uncompress()` into a
/// buffer of `max_out` bytes; `None` on any error (bad header, preset
/// dictionary, malformed stream, Adler-32 mismatch, output overflow).
pub fn uncompress(data: &[u8], max_out: usize) -> Option<Vec<u8>> {
    if data.len() < 2 {
        return None;
    }
    let (cmf, flg) = (data[0], data[1]);
    if !((cmf as u32) << 8 | flg as u32).is_multiple_of(31) || cmf & 0x0f != 8 || (cmf >> 4) > 7 {
        return None;
    }
    if flg & 0x20 != 0 {
        return None; // preset dictionary
    }
    let mut b = Bits {
        data: &data[2..],
        pos: 0,
        buf: 0,
        cnt: 0,
    };
    let mut out = Vec::with_capacity(max_out.min(1 << 24));
    inflate_stream(&mut b, &mut out, max_out).ok()?;
    // Re-align to the byte after the last block, then read the trailer.
    let r = b.cnt % 8;
    b.drop_bits(r);
    let mut trailer = [0u8; 4];
    for t in &mut trailer {
        *t = b.take(8).ok()? as u8;
    }
    if u32::from_be_bytes(trailer) != adler32(1, &out) {
        return None;
    }
    Some(out)
}
