//! Port of zlib's `deflate.c` (LZ77 with hash chains and lazy matching) for a
//! single `deflate(strm, Z_FINISH)` call over the whole input with an output
//! buffer large enough to hold the result — what `compress()` and
//! `deflateBound()`-sized one-shot compression do.

use alloc::vec::Vec;

use super::checksum::adler32;
use super::trees::Trees;

const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 258;
const MIN_LOOKAHEAD: usize = MAX_MATCH + MIN_MATCH + 1;
const WIN_INIT: usize = MAX_MATCH;
const TOO_FAR: usize = 4096;
const NIL: usize = 0;
const MAX_STORED: usize = 65535;

/// Default parameters: `windowBits` 15, `memLevel` 8.
const W_BITS: u32 = 15;
const MEM_LEVEL: u32 = 8;

/// zlib's `configuration_table`: good, lazy, nice, chain.
const CONFIG: [(usize, usize, usize, usize); 10] = [
    (0, 0, 0, 0),
    (4, 4, 8, 4),
    (4, 5, 16, 8),
    (4, 6, 32, 32),
    (4, 4, 16, 16),
    (8, 16, 32, 32),
    (8, 16, 128, 128),
    (8, 32, 128, 256),
    (32, 128, 258, 1024),
    (32, 258, 258, 4096),
];

struct Deflater<'a> {
    input: &'a [u8],
    next_in: usize,

    w_size: usize,
    w_mask: usize,
    window: Vec<u8>,
    window_size: usize,
    prev: Vec<u16>,
    head: Vec<u16>,

    ins_h: usize,
    hash_mask: usize,
    hash_shift: u32,

    block_start: isize,
    match_length: usize,
    prev_match: usize,
    match_available: bool,
    strstart: usize,
    match_start: usize,
    lookahead: usize,
    prev_length: usize,

    max_chain_length: usize,
    max_lazy_match: usize,
    good_match: usize,
    nice_match: usize,

    insert: usize,
    high_water: usize,

    tr: Trees,
}

impl<'a> Deflater<'a> {
    fn new(input: &'a [u8], level: usize, out: Vec<u8>) -> Self {
        let w_size = 1usize << W_BITS;
        let hash_bits = MEM_LEVEL + 7;
        let hash_size = 1usize << hash_bits;
        let lit_bufsize = 1usize << (MEM_LEVEL + 6);
        let (good, lazy, nice, chain) = CONFIG[level];
        Deflater {
            input,
            next_in: 0,
            w_size,
            w_mask: w_size - 1,
            window: alloc::vec![0u8; 2 * w_size],
            window_size: 2 * w_size,
            prev: alloc::vec![0u16; w_size],
            head: alloc::vec![0u16; hash_size],
            ins_h: 0,
            hash_mask: hash_size - 1,
            hash_shift: hash_bits.div_ceil(MIN_MATCH as u32),
            block_start: 0,
            match_length: MIN_MATCH - 1,
            prev_match: 0,
            match_available: false,
            strstart: 0,
            match_start: 0,
            lookahead: 0,
            prev_length: MIN_MATCH - 1,
            max_chain_length: chain,
            max_lazy_match: lazy,
            good_match: good,
            nice_match: nice,
            insert: 0,
            high_water: 0,
            tr: Trees::new(lit_bufsize, out),
        }
    }

    #[inline]
    fn avail_in(&self) -> usize {
        self.input.len() - self.next_in
    }

    #[inline]
    fn max_dist(&self) -> usize {
        self.w_size - MIN_LOOKAHEAD
    }

    #[inline]
    fn update_hash(&mut self, c: u8) {
        self.ins_h = ((self.ins_h << self.hash_shift) ^ c as usize) & self.hash_mask;
    }

    /// `INSERT_STRING`: returns the previous head of the hash chain.
    #[inline]
    fn insert_string(&mut self, s: usize) -> usize {
        self.update_hash(self.window[s + MIN_MATCH - 1]);
        let h = self.head[self.ins_h];
        self.prev[s & self.w_mask] = h;
        self.head[self.ins_h] = s as u16;
        h as usize
    }

    fn slide_hash(&mut self) {
        let wsize = self.w_size;
        for p in self.head.iter_mut().chain(self.prev.iter_mut()) {
            let m = *p as usize;
            *p = if m >= wsize {
                (m - wsize) as u16
            } else {
                NIL as u16
            };
        }
    }

    fn read_buf(&mut self, at: usize, size: usize) -> usize {
        let len = self.avail_in().min(size);
        if len == 0 {
            return 0;
        }
        self.window[at..at + len].copy_from_slice(&self.input[self.next_in..self.next_in + len]);
        self.next_in += len;
        len
    }

    fn fill_window(&mut self) {
        let wsize = self.w_size;
        loop {
            let mut more = self.window_size - self.lookahead - self.strstart;
            if self.strstart >= wsize + self.max_dist() {
                self.window.copy_within(wsize..2 * wsize - more, 0);
                self.match_start = self.match_start.wrapping_sub(wsize);
                self.strstart -= wsize;
                self.block_start -= wsize as isize;
                if self.insert > self.strstart {
                    self.insert = self.strstart;
                }
                self.slide_hash();
                more += wsize;
            }
            if self.avail_in() == 0 {
                break;
            }
            let n = self.read_buf(self.strstart + self.lookahead, more);
            self.lookahead += n;

            if self.lookahead + self.insert >= MIN_MATCH {
                let mut s = self.strstart - self.insert;
                self.ins_h = self.window[s] as usize;
                self.update_hash(self.window[s + 1]);
                while self.insert != 0 {
                    self.update_hash(self.window[s + MIN_MATCH - 1]);
                    self.prev[s & self.w_mask] = self.head[self.ins_h];
                    self.head[self.ins_h] = s as u16;
                    s += 1;
                    self.insert -= 1;
                    if self.lookahead + self.insert < MIN_MATCH {
                        break;
                    }
                }
            }
            if !(self.lookahead < MIN_LOOKAHEAD && self.avail_in() != 0) {
                break;
            }
        }
        // Zero WIN_INIT bytes past the data (the window starts zeroed, but the
        // upper half keeps stale bytes after a slide: mirror zlib exactly).
        if self.high_water < self.window_size {
            let curr = self.strstart + self.lookahead;
            if self.high_water < curr {
                let init = (self.window_size - curr).min(WIN_INIT);
                self.window[curr..curr + init].fill(0);
                self.high_water = curr + init;
            } else if self.high_water < curr + WIN_INIT {
                let init =
                    (curr + WIN_INIT - self.high_water).min(self.window_size - self.high_water);
                self.window[self.high_water..self.high_water + init].fill(0);
                self.high_water += init;
            }
        }
    }

    fn longest_match(&mut self, mut cur_match: usize) -> usize {
        let mut chain_length = self.max_chain_length;
        let scan = self.strstart;
        let mut best_len = self.prev_length;
        let mut nice_match = self.nice_match;
        let limit = if self.strstart > self.max_dist() {
            self.strstart - self.max_dist()
        } else {
            NIL
        };
        let strend = self.strstart + MAX_MATCH;
        let win = &self.window[..];
        let mut scan_end1 = win[scan + best_len - 1];
        let mut scan_end = win[scan + best_len];
        if self.prev_length >= self.good_match {
            chain_length >>= 2;
        }
        if nice_match > self.lookahead {
            nice_match = self.lookahead;
        }
        loop {
            let m = cur_match;
            if win[m + best_len] == scan_end
                && win[m + best_len - 1] == scan_end1
                && win[m] == win[scan]
                && win[m + 1] == win[scan + 1]
            {
                // scan[2] == match[2] is implied by the hash; compare from
                // offset 3 like zlib (up to strend, 8 bytes per check).
                let mut s = scan + 2;
                let mut mm = m + 2;
                loop {
                    let mut stop = false;
                    for _ in 0..8 {
                        s += 1;
                        mm += 1;
                        if win[s] != win[mm] {
                            stop = true;
                            break;
                        }
                    }
                    if stop || s >= strend {
                        break;
                    }
                }
                let len = MAX_MATCH - (strend - s);
                if len > best_len {
                    self.match_start = cur_match;
                    best_len = len;
                    if len >= nice_match {
                        break;
                    }
                    scan_end1 = win[scan + best_len - 1];
                    scan_end = win[scan + best_len];
                }
            }
            cur_match = self.prev[cur_match & self.w_mask] as usize;
            if cur_match <= limit {
                break;
            }
            chain_length -= 1;
            if chain_length == 0 {
                break;
            }
        }
        best_len.min(self.lookahead)
    }

    /// `FLUSH_BLOCK_ONLY`.
    fn flush_block(&mut self, last: bool) {
        let stored_len = (self.strstart as isize - self.block_start) as usize;
        let buf = if self.block_start >= 0 {
            let b = self.block_start as usize;
            Some(&self.window[b..b + stored_len])
        } else {
            None
        };
        self.tr.flush_block(buf, stored_len as u64, last);
        self.block_start = self.strstart as isize;
    }

    fn deflate_fast(&mut self) {
        loop {
            if self.lookahead < MIN_LOOKAHEAD {
                self.fill_window();
                if self.lookahead == 0 {
                    break;
                }
            }
            let mut hash_head = NIL;
            if self.lookahead >= MIN_MATCH {
                hash_head = self.insert_string(self.strstart);
            }
            if hash_head != NIL && self.strstart - hash_head <= self.max_dist() {
                self.match_length = self.longest_match(hash_head);
            }
            let bflush;
            if self.match_length >= MIN_MATCH {
                bflush = self.tr.tally_dist(
                    self.strstart - self.match_start,
                    self.match_length - MIN_MATCH,
                );
                self.lookahead -= self.match_length;
                // max_insert_length == max_lazy_match
                if self.match_length <= self.max_lazy_match && self.lookahead >= MIN_MATCH {
                    self.match_length -= 1;
                    loop {
                        self.strstart += 1;
                        self.insert_string(self.strstart);
                        self.match_length -= 1;
                        if self.match_length == 0 {
                            break;
                        }
                    }
                    self.strstart += 1;
                } else {
                    self.strstart += self.match_length;
                    self.match_length = 0;
                    self.ins_h = self.window[self.strstart] as usize;
                    self.update_hash(self.window[self.strstart + 1]);
                }
            } else {
                bflush = self.tr.tally_lit(self.window[self.strstart]);
                self.lookahead -= 1;
                self.strstart += 1;
            }
            if bflush {
                self.flush_block(false);
            }
        }
        self.insert = self.strstart.min(MIN_MATCH - 1);
        self.flush_block(true);
    }

    fn deflate_slow(&mut self) {
        loop {
            if self.lookahead < MIN_LOOKAHEAD {
                self.fill_window();
                if self.lookahead == 0 {
                    break;
                }
            }
            let mut hash_head = NIL;
            if self.lookahead >= MIN_MATCH {
                hash_head = self.insert_string(self.strstart);
            }
            self.prev_length = self.match_length;
            self.prev_match = self.match_start;
            self.match_length = MIN_MATCH - 1;
            if hash_head != NIL
                && self.prev_length < self.max_lazy_match
                && self.strstart - hash_head <= self.max_dist()
            {
                self.match_length = self.longest_match(hash_head);
                if self.match_length <= 5
                    && self.match_length == MIN_MATCH
                    && self.strstart.wrapping_sub(self.match_start) > TOO_FAR
                {
                    self.match_length = MIN_MATCH - 1;
                }
            }
            if self.prev_length >= MIN_MATCH && self.match_length <= self.prev_length {
                let max_insert = self.strstart + self.lookahead - MIN_MATCH;
                let bflush = self.tr.tally_dist(
                    self.strstart - 1 - self.prev_match,
                    self.prev_length - MIN_MATCH,
                );
                self.lookahead -= self.prev_length - 1;
                self.prev_length -= 2;
                loop {
                    self.strstart += 1;
                    if self.strstart <= max_insert {
                        self.insert_string(self.strstart);
                    }
                    self.prev_length -= 1;
                    if self.prev_length == 0 {
                        break;
                    }
                }
                self.match_available = false;
                self.match_length = MIN_MATCH - 1;
                self.strstart += 1;
                if bflush {
                    self.flush_block(false);
                }
            } else if self.match_available {
                let bflush = self.tr.tally_lit(self.window[self.strstart - 1]);
                if bflush {
                    self.flush_block(false);
                }
                self.strstart += 1;
                self.lookahead -= 1;
            } else {
                self.match_available = true;
                self.strstart += 1;
                self.lookahead -= 1;
            }
        }
        if self.match_available {
            self.tr.tally_lit(self.window[self.strstart - 1]);
            self.match_available = false;
        }
        self.insert = self.strstart.min(MIN_MATCH - 1);
        self.flush_block(true);
    }

    /// `deflate_stored` with all the input and ample output: stored blocks of
    /// up to 65535 bytes copied straight from the input.
    fn deflate_stored(&mut self) {
        loop {
            let len = MAX_STORED.min(self.avail_in());
            let last = len == self.avail_in();
            let start = self.next_in;
            self.tr
                .bw
                .stored_block(&self.input[start..start + len], last);
            self.next_in += len;
            if last {
                break;
            }
        }
    }
}

/// Compress `data` as a raw DEFLATE stream (zlib's `deflateInit2(level,
/// Z_DEFLATED, -15, 8, Z_DEFAULT_STRATEGY)` then one `deflate(Z_FINISH)`),
/// byte-identical to zlib. `level` is clamped to 0..=9; -1 means 6
/// (`Z_DEFAULT_COMPRESSION`).
pub fn deflate_raw(data: &[u8], level: i32) -> Vec<u8> {
    let out = Vec::with_capacity(deflate_bound(data.len(), false));
    run(data, norm_level(level), out)
}

fn norm_level(level: i32) -> usize {
    if level < 0 { 6 } else { level.min(9) as usize }
}

fn run(data: &[u8], level: usize, out: Vec<u8>) -> Vec<u8> {
    let mut s = Deflater::new(data, level, out);
    match level {
        0 => s.deflate_stored(),
        1..=3 => s.deflate_fast(),
        _ => s.deflate_slow(),
    }
    s.tr.bw.out
}

/// Compress `data` in the zlib format (RFC 1950: header, raw DEFLATE,
/// big-endian Adler-32) like zlib's `compress2(dest, &len, data, n, level)`.
pub fn compress(data: &[u8], level: i32) -> Vec<u8> {
    let level = norm_level(level);
    let mut out = Vec::with_capacity(compress_bound(data.len()));
    let level_flags: u32 = match level {
        0 | 1 => 0,
        2..=5 => 1,
        6 => 2,
        _ => 3,
    };
    let mut header: u32 = (8 + ((W_BITS - 8) << 4)) << 8;
    header |= level_flags << 6;
    header += 31 - (header % 31);
    out.push((header >> 8) as u8);
    out.push(header as u8);
    let mut out = run(data, level, out);
    out.extend_from_slice(&adler32(1, data).to_be_bytes());
    out
}

/// zlib's `compressBound()`.
pub fn compress_bound(n: usize) -> usize {
    n + (n >> 12) + (n >> 14) + (n >> 25) + 13
}

/// zlib's `deflateBound()` for the default window and memory level, raw
/// (`zlib_wrapper` false) or with the zlib wrapper.
pub fn deflate_bound(n: usize, zlib_wrapper: bool) -> usize {
    let wraplen = if zlib_wrapper { 6 } else { 0 };
    n + (n >> 12) + (n >> 14) + (n >> 25) + 13 - 6 + wraplen
}
