//! Port of zlib's `trees.c`: Huffman tree construction (zlib's heap and
//! tie-breaking), the stored / static / dynamic block choice of
//! `_tr_flush_block`, the symbol buffer and the bit buffer.

use alloc::vec::Vec;

pub(super) const LENGTH_CODES: usize = 29;
pub(super) const LITERALS: usize = 256;
pub(super) const L_CODES: usize = LITERALS + 1 + LENGTH_CODES;
pub(super) const D_CODES: usize = 30;
pub(super) const BL_CODES: usize = 19;
pub(super) const HEAP_SIZE: usize = 2 * L_CODES + 1;
const MAX_BITS: usize = 15;
const MAX_BL_BITS: usize = 7;
const END_BLOCK: usize = 256;
const REP_3_6: usize = 16;
const REPZ_3_10: usize = 17;
const REPZ_11_138: usize = 18;
const BUF_SIZE: i32 = 16;

const STORED_BLOCK: u32 = 0;
const STATIC_TREES: u32 = 1;
const DYN_TREES: u32 = 2;

const EXTRA_LBITS: [u8; LENGTH_CODES] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const EXTRA_DBITS: [u8; D_CODES] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
const EXTRA_BLBITS: [u8; BL_CODES] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 3, 7];
const BL_ORDER: [u8; BL_CODES] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// zlib's `ct_data`: two 16-bit unions. `fc` is the frequency while a tree is
/// being built and the code afterwards; `dl` is the father node while the heap
/// is merged and the bit length afterwards. The aliasing is load-bearing
/// (`gen_bitlen` reads a father's length through the son's `dad`).
#[derive(Clone, Copy, Default)]
pub(super) struct Ct {
    pub(super) fc: u16,
    pub(super) dl: u16,
}

const fn bi_reverse(mut code: u32, mut len: u32) -> u32 {
    let mut res = 0u32;
    loop {
        res |= code & 1;
        code >>= 1;
        res <<= 1;
        len -= 1;
        if len == 0 {
            break;
        }
    }
    res >> 1
}

struct Tables {
    static_ltree: [Ct; L_CODES + 2],
    static_dtree: [Ct; D_CODES],
    dist_code: [u8; 512],
    length_code: [u8; 256],
    base_length: [u16; LENGTH_CODES],
    base_dist: [u16; D_CODES],
}

/// `tr_static_init`, evaluated at compile time.
const TABLES: Tables = {
    let mut t = Tables {
        static_ltree: [Ct { fc: 0, dl: 0 }; L_CODES + 2],
        static_dtree: [Ct { fc: 0, dl: 0 }; D_CODES],
        dist_code: [0; 512],
        length_code: [0; 256],
        base_length: [0; LENGTH_CODES],
        base_dist: [0; D_CODES],
    };
    let mut length = 0usize;
    let mut code = 0usize;
    while code < LENGTH_CODES - 1 {
        t.base_length[code] = length as u16;
        let mut n = 0;
        while n < (1 << EXTRA_LBITS[code]) {
            t.length_code[length] = code as u8;
            length += 1;
            n += 1;
        }
        code += 1;
    }
    t.length_code[length - 1] = code as u8;
    let mut dist = 0usize;
    code = 0;
    while code < 16 {
        t.base_dist[code] = dist as u16;
        let mut n = 0;
        while n < (1 << EXTRA_DBITS[code]) {
            t.dist_code[dist] = code as u8;
            dist += 1;
            n += 1;
        }
        code += 1;
    }
    dist >>= 7;
    while code < D_CODES {
        t.base_dist[code] = (dist << 7) as u16;
        let mut n = 0;
        while n < (1 << (EXTRA_DBITS[code] - 7)) {
            t.dist_code[256 + dist] = code as u8;
            dist += 1;
            n += 1;
        }
        code += 1;
    }
    let mut bl_count = [0u16; MAX_BITS + 1];
    let mut n = 0;
    while n <= 287 {
        let len = if n <= 143 {
            8
        } else if n <= 255 {
            9
        } else if n <= 279 {
            7
        } else {
            8
        };
        t.static_ltree[n].dl = len;
        bl_count[len as usize] += 1;
        n += 1;
    }
    // gen_codes(static_ltree, L_CODES+1, bl_count)
    let mut next_code = [0u16; MAX_BITS + 1];
    let mut c = 0u32;
    let mut bits = 1;
    while bits <= MAX_BITS {
        c = (c + bl_count[bits - 1] as u32) << 1;
        next_code[bits] = c as u16;
        bits += 1;
    }
    n = 0;
    while n <= L_CODES + 1 {
        let len = t.static_ltree[n].dl as usize;
        t.static_ltree[n].fc = bi_reverse(next_code[len] as u32, len as u32) as u16;
        next_code[len] += 1;
        n += 1;
    }
    n = 0;
    while n < D_CODES {
        t.static_dtree[n].dl = 5;
        t.static_dtree[n].fc = bi_reverse(n as u32, 5) as u16;
        n += 1;
    }
    t
};

#[inline]
pub(super) fn d_code(dist: usize) -> usize {
    if dist < 256 {
        TABLES.dist_code[dist] as usize
    } else {
        TABLES.dist_code[256 + (dist >> 7)] as usize
    }
}

struct StaticDesc {
    stree: Option<&'static [Ct]>,
    extra: &'static [u8],
    extra_base: usize,
    elems: usize,
    max_length: usize,
}

const STATIC_L_DESC: StaticDesc = StaticDesc {
    stree: Some(&TABLES.static_ltree),
    extra: &EXTRA_LBITS,
    extra_base: LITERALS + 1,
    elems: L_CODES,
    max_length: MAX_BITS,
};
const STATIC_D_DESC: StaticDesc = StaticDesc {
    stree: Some(&TABLES.static_dtree),
    extra: &EXTRA_DBITS,
    extra_base: 0,
    elems: D_CODES,
    max_length: MAX_BITS,
};
const STATIC_BL_DESC: StaticDesc = StaticDesc {
    stree: None,
    extra: &EXTRA_BLBITS,
    extra_base: 0,
    elems: BL_CODES,
    max_length: MAX_BL_BITS,
};

/// The bit buffer (`bi_buf` / `bi_valid`) and the output it feeds.
pub(super) struct BitWriter {
    pub(super) out: Vec<u8>,
    bi_buf: u16,
    bi_valid: i32,
}

impl BitWriter {
    pub(super) fn new(out: Vec<u8>) -> Self {
        BitWriter {
            out,
            bi_buf: 0,
            bi_valid: 0,
        }
    }

    #[inline]
    fn put_short(&mut self, w: u16) {
        self.out.push(w as u8);
        self.out.push((w >> 8) as u8);
    }

    #[inline]
    pub(super) fn send_bits(&mut self, value: u32, length: i32) {
        if self.bi_valid > BUF_SIZE - length {
            let val = value as u16 as u32;
            self.bi_buf |= (val << self.bi_valid) as u16;
            let b = self.bi_buf;
            self.put_short(b);
            self.bi_buf = (val >> (BUF_SIZE - self.bi_valid)) as u16;
            self.bi_valid += length - BUF_SIZE;
        } else {
            self.bi_buf |= ((value as u16 as u32) << self.bi_valid) as u16;
            self.bi_valid += length;
        }
    }

    #[inline]
    fn send_code(&mut self, c: usize, tree: &[Ct]) {
        self.send_bits(tree[c].fc as u32, tree[c].dl as i32);
    }

    /// `bi_windup`: flush the bit buffer and align on a byte boundary.
    pub(super) fn windup(&mut self) {
        if self.bi_valid > 8 {
            let b = self.bi_buf;
            self.put_short(b);
        } else if self.bi_valid > 0 {
            self.out.push(self.bi_buf as u8);
        }
        self.bi_buf = 0;
        self.bi_valid = 0;
    }

    /// `_tr_stored_block`.
    pub(super) fn stored_block(&mut self, buf: &[u8], last: bool) {
        self.send_bits((STORED_BLOCK << 1) + last as u32, 3);
        self.windup();
        let len = buf.len() as u16;
        self.put_short(len);
        self.put_short(!len);
        self.out.extend_from_slice(buf);
    }
}

/// The Huffman-building scratch state shared by the three trees.
struct HeapState {
    bl_count: [u16; MAX_BITS + 1],
    heap: [i32; 2 * L_CODES + 1],
    heap_len: usize,
    heap_max: usize,
    depth: [u8; 2 * L_CODES + 1],
    opt_len: u64,
    static_len: u64,
}

#[inline]
fn smaller(tree: &[Ct], n: usize, m: usize, depth: &[u8]) -> bool {
    tree[n].fc < tree[m].fc || (tree[n].fc == tree[m].fc && depth[n] <= depth[m])
}

impl HeapState {
    fn pqdownheap(&mut self, tree: &[Ct], mut k: usize) {
        let v = self.heap[k];
        let mut j = k << 1;
        while j <= self.heap_len {
            if j < self.heap_len
                && smaller(
                    tree,
                    self.heap[j + 1] as usize,
                    self.heap[j] as usize,
                    &self.depth,
                )
            {
                j += 1;
            }
            if smaller(tree, v as usize, self.heap[j] as usize, &self.depth) {
                break;
            }
            self.heap[k] = self.heap[j];
            k = j;
            j <<= 1;
        }
        self.heap[k] = v;
    }

    fn gen_bitlen(&mut self, tree: &mut [Ct], max_code: i32, desc: &StaticDesc) {
        let max_length = desc.max_length;
        let mut overflow = 0i32;
        for b in self.bl_count.iter_mut() {
            *b = 0;
        }
        tree[self.heap[self.heap_max] as usize].dl = 0;
        let mut h = self.heap_max + 1;
        while h < HEAP_SIZE {
            let n = self.heap[h] as usize;
            let mut bits = tree[tree[n].dl as usize].dl as usize + 1;
            if bits > max_length {
                bits = max_length;
                overflow += 1;
            }
            tree[n].dl = bits as u16;
            h += 1;
            if n as i32 > max_code {
                continue;
            }
            self.bl_count[bits] += 1;
            let xbits = if n >= desc.extra_base {
                desc.extra[n - desc.extra_base] as u64
            } else {
                0
            };
            let f = tree[n].fc as u64;
            self.opt_len = self.opt_len.wrapping_add(f * (bits as u64 + xbits));
            if let Some(st) = desc.stree {
                self.static_len = self.static_len.wrapping_add(f * (st[n].dl as u64 + xbits));
            }
        }
        if overflow == 0 {
            return;
        }
        loop {
            let mut bits = max_length - 1;
            while self.bl_count[bits] == 0 {
                bits -= 1;
            }
            self.bl_count[bits] -= 1;
            self.bl_count[bits + 1] += 2;
            self.bl_count[max_length] -= 1;
            overflow -= 2;
            if overflow <= 0 {
                break;
            }
        }
        let mut h = HEAP_SIZE;
        let mut bits = max_length;
        while bits != 0 {
            let mut n = self.bl_count[bits];
            while n != 0 {
                h -= 1;
                let m = self.heap[h] as usize;
                if m as i32 > max_code {
                    continue;
                }
                if tree[m].dl as usize != bits {
                    let delta = (bits as u64).wrapping_sub(tree[m].dl as u64);
                    self.opt_len = self
                        .opt_len
                        .wrapping_add(delta.wrapping_mul(tree[m].fc as u64));
                    tree[m].dl = bits as u16;
                }
                n -= 1;
            }
            bits -= 1;
        }
    }

    /// `build_tree`: returns the tree's `max_code`.
    fn build_tree(&mut self, tree: &mut [Ct], desc: &StaticDesc) -> i32 {
        let elems = desc.elems;
        let mut max_code: i32 = -1;
        self.heap_len = 0;
        self.heap_max = HEAP_SIZE;
        for n in 0..elems {
            if tree[n].fc != 0 {
                self.heap_len += 1;
                self.heap[self.heap_len] = n as i32;
                max_code = n as i32;
                self.depth[n] = 0;
            } else {
                tree[n].dl = 0;
            }
        }
        while self.heap_len < 2 {
            let node = if max_code < 2 {
                max_code += 1;
                max_code as usize
            } else {
                0
            };
            self.heap_len += 1;
            self.heap[self.heap_len] = node as i32;
            tree[node].fc = 1;
            self.depth[node] = 0;
            self.opt_len = self.opt_len.wrapping_sub(1);
            if let Some(st) = desc.stree {
                self.static_len = self.static_len.wrapping_sub(st[node].dl as u64);
            }
        }
        let mut n = self.heap_len / 2;
        while n >= 1 {
            self.pqdownheap(tree, n);
            n -= 1;
        }
        let mut node = elems;
        loop {
            // pqremove
            let n = self.heap[1] as usize;
            self.heap[1] = self.heap[self.heap_len];
            self.heap_len -= 1;
            self.pqdownheap(tree, 1);
            let m = self.heap[1] as usize;
            self.heap_max -= 1;
            self.heap[self.heap_max] = n as i32;
            self.heap_max -= 1;
            self.heap[self.heap_max] = m as i32;
            tree[node].fc = tree[n].fc.wrapping_add(tree[m].fc);
            self.depth[node] = self.depth[n].max(self.depth[m]).wrapping_add(1);
            tree[n].dl = node as u16;
            tree[m].dl = node as u16;
            self.heap[1] = node as i32;
            node += 1;
            self.pqdownheap(tree, 1);
            if self.heap_len < 2 {
                break;
            }
        }
        self.heap_max -= 1;
        self.heap[self.heap_max] = self.heap[1];
        self.gen_bitlen(tree, max_code, desc);
        gen_codes(tree, max_code, &self.bl_count);
        max_code
    }
}

fn gen_codes(tree: &mut [Ct], max_code: i32, bl_count: &[u16; MAX_BITS + 1]) {
    let mut next_code = [0u16; MAX_BITS + 1];
    let mut code: u32 = 0;
    for bits in 1..=MAX_BITS {
        code = (code + bl_count[bits - 1] as u32) << 1;
        next_code[bits] = code as u16;
    }
    let mut n = 0i32;
    while n <= max_code {
        let len = tree[n as usize].dl as usize;
        n += 1;
        if len == 0 {
            continue;
        }
        tree[(n - 1) as usize].fc = bi_reverse(next_code[len] as u32, len as u32) as u16;
        next_code[len] = next_code[len].wrapping_add(1);
    }
}

/// The trees, the symbol buffer and the bit writer of a deflate stream.
pub(super) struct Trees {
    dyn_ltree: [Ct; HEAP_SIZE],
    dyn_dtree: [Ct; 2 * D_CODES + 1],
    bl_tree: [Ct; 2 * BL_CODES + 1],
    hs: HeapState,
    sym_buf: Vec<u8>,
    pub(super) sym_next: usize,
    sym_end: usize,
    pub(super) bw: BitWriter,
}

impl Trees {
    /// `_tr_init` for a stream whose symbol buffer holds `lit_bufsize`
    /// symbols.
    pub(super) fn new(lit_bufsize: usize, out: Vec<u8>) -> Self {
        let mut t = Trees {
            dyn_ltree: [Ct::default(); HEAP_SIZE],
            dyn_dtree: [Ct::default(); 2 * D_CODES + 1],
            bl_tree: [Ct::default(); 2 * BL_CODES + 1],
            hs: HeapState {
                bl_count: [0; MAX_BITS + 1],
                heap: [0; 2 * L_CODES + 1],
                heap_len: 0,
                heap_max: 0,
                depth: [0; 2 * L_CODES + 1],
                opt_len: 0,
                static_len: 0,
            },
            sym_buf: alloc::vec![0u8; lit_bufsize * 3],
            sym_next: 0,
            sym_end: (lit_bufsize - 1) * 3,
            bw: BitWriter::new(out),
        };
        t.init_block();
        t
    }

    fn init_block(&mut self) {
        for c in &mut self.dyn_ltree[..L_CODES] {
            c.fc = 0;
        }
        for c in &mut self.dyn_dtree[..D_CODES] {
            c.fc = 0;
        }
        for c in &mut self.bl_tree[..BL_CODES] {
            c.fc = 0;
        }
        self.dyn_ltree[END_BLOCK].fc = 1;
        self.hs.opt_len = 0;
        self.hs.static_len = 0;
        self.sym_next = 0;
    }

    /// `_tr_tally_lit`: returns true when the block must be flushed.
    #[inline]
    pub(super) fn tally_lit(&mut self, c: u8) -> bool {
        self.sym_buf[self.sym_next] = 0;
        self.sym_buf[self.sym_next + 1] = 0;
        self.sym_buf[self.sym_next + 2] = c;
        self.sym_next += 3;
        self.dyn_ltree[c as usize].fc = self.dyn_ltree[c as usize].fc.wrapping_add(1);
        self.sym_next == self.sym_end
    }

    /// `_tr_tally_dist`: `dist` is the match distance, `len` the match length
    /// minus `MIN_MATCH`.
    #[inline]
    pub(super) fn tally_dist(&mut self, dist: usize, len: usize) -> bool {
        self.sym_buf[self.sym_next] = dist as u8;
        self.sym_buf[self.sym_next + 1] = (dist >> 8) as u8;
        self.sym_buf[self.sym_next + 2] = len as u8;
        self.sym_next += 3;
        let lc = TABLES.length_code[len & 0xff] as usize + LITERALS + 1;
        self.dyn_ltree[lc].fc = self.dyn_ltree[lc].fc.wrapping_add(1);
        let dc = d_code((dist as u16).wrapping_sub(1) as usize);
        self.dyn_dtree[dc].fc = self.dyn_dtree[dc].fc.wrapping_add(1);
        self.sym_next == self.sym_end
    }

    /// `scan_tree`: count the bit-length codes `send_tree` will use.
    fn scan_tree(tree: &mut [Ct], bl_tree: &mut [Ct], max_code: i32) {
        let mut prevlen: i32 = -1;
        let mut nextlen = tree[0].dl as i32;
        let mut count = 0;
        let (mut max_count, mut min_count) = (7, 4);
        if nextlen == 0 {
            max_count = 138;
            min_count = 3;
        }
        tree[(max_code + 1) as usize].dl = 0xffff;
        for n in 0..=max_code as usize {
            let curlen = nextlen;
            nextlen = tree[n + 1].dl as i32;
            count += 1;
            if count < max_count && curlen == nextlen {
                continue;
            } else if count < min_count {
                let c = &mut bl_tree[curlen as usize].fc;
                *c = c.wrapping_add(count as u16);
            } else if curlen != 0 {
                if curlen != prevlen {
                    bl_tree[curlen as usize].fc += 1;
                }
                bl_tree[REP_3_6].fc += 1;
            } else if count <= 10 {
                bl_tree[REPZ_3_10].fc += 1;
            } else {
                bl_tree[REPZ_11_138].fc += 1;
            }
            count = 0;
            prevlen = curlen;
            if nextlen == 0 {
                max_count = 138;
                min_count = 3;
            } else if curlen == nextlen {
                max_count = 6;
                min_count = 3;
            } else {
                max_count = 7;
                min_count = 4;
            }
        }
    }

    /// `send_tree`: emit a tree's lengths with the bit-length codes.
    fn send_tree(bw: &mut BitWriter, tree: &[Ct], bl_tree: &[Ct], max_code: i32) {
        let mut prevlen: i32 = -1;
        let mut nextlen = tree[0].dl as i32;
        let mut count: i32 = 0;
        let (mut max_count, mut min_count) = (7, 4);
        if nextlen == 0 {
            max_count = 138;
            min_count = 3;
        }
        for n in 0..=max_code as usize {
            let curlen = nextlen;
            nextlen = tree[n + 1].dl as i32;
            count += 1;
            if count < max_count && curlen == nextlen {
                continue;
            } else if count < min_count {
                loop {
                    bw.send_code(curlen as usize, bl_tree);
                    count -= 1;
                    if count == 0 {
                        break;
                    }
                }
            } else if curlen != 0 {
                if curlen != prevlen {
                    bw.send_code(curlen as usize, bl_tree);
                    count -= 1;
                }
                bw.send_code(REP_3_6, bl_tree);
                bw.send_bits((count - 3) as u32, 2);
            } else if count <= 10 {
                bw.send_code(REPZ_3_10, bl_tree);
                bw.send_bits((count - 3) as u32, 3);
            } else {
                bw.send_code(REPZ_11_138, bl_tree);
                bw.send_bits((count - 11) as u32, 7);
            }
            count = 0;
            prevlen = curlen;
            if nextlen == 0 {
                max_count = 138;
                min_count = 3;
            } else if curlen == nextlen {
                max_count = 6;
                min_count = 3;
            } else {
                max_count = 7;
                min_count = 4;
            }
        }
    }

    /// `compress_block`: emit the buffered symbols with the given trees.
    fn compress_block(bw: &mut BitWriter, syms: &[u8], ltree: &[Ct], dtree: &[Ct]) {
        for s in syms.as_chunks::<3>().0 {
            let mut dist = s[0] as usize | (s[1] as usize) << 8;
            let mut lc = s[2] as usize;
            if dist == 0 {
                bw.send_code(lc, ltree);
            } else {
                let code = TABLES.length_code[lc] as usize;
                bw.send_code(code + LITERALS + 1, ltree);
                let extra = EXTRA_LBITS[code];
                if extra != 0 {
                    lc -= TABLES.base_length[code] as usize;
                    bw.send_bits(lc as u32, extra as i32);
                }
                dist -= 1;
                let code = d_code(dist);
                bw.send_code(code, dtree);
                let extra = EXTRA_DBITS[code];
                if extra != 0 {
                    dist -= TABLES.base_dist[code] as usize;
                    bw.send_bits(dist as u32, extra as i32);
                }
            }
        }
        bw.send_code(END_BLOCK, ltree);
    }

    /// `_tr_flush_block` (level > 0): emit the current block as stored,
    /// static or dynamic, whichever is smallest. `buf` is the block's
    /// uncompressed bytes when they are still in the window.
    pub(super) fn flush_block(&mut self, buf: Option<&[u8]>, stored_len: u64, last: bool) {
        let l_max = self.hs.build_tree(&mut self.dyn_ltree, &STATIC_L_DESC);
        let d_max = self.hs.build_tree(&mut self.dyn_dtree, &STATIC_D_DESC);
        // build_bl_tree
        Self::scan_tree(&mut self.dyn_ltree, &mut self.bl_tree, l_max);
        Self::scan_tree(&mut self.dyn_dtree, &mut self.bl_tree, d_max);
        self.hs.build_tree(&mut self.bl_tree, &STATIC_BL_DESC);
        let mut max_blindex = BL_CODES - 1;
        while max_blindex >= 3 {
            if self.bl_tree[BL_ORDER[max_blindex] as usize].dl != 0 {
                break;
            }
            max_blindex -= 1;
        }
        self.hs.opt_len = self
            .hs
            .opt_len
            .wrapping_add(3 * (max_blindex as u64 + 1) + 5 + 5 + 4);

        let mut opt_lenb = self.hs.opt_len.wrapping_add(3 + 7) >> 3;
        let static_lenb = self.hs.static_len.wrapping_add(3 + 7) >> 3;
        if static_lenb <= opt_lenb {
            opt_lenb = static_lenb;
        }
        let syms_end = self.sym_next;
        match buf {
            Some(b) if stored_len + 4 <= opt_lenb => {
                self.bw.stored_block(b, last);
            }
            _ if static_lenb == opt_lenb => {
                self.bw.send_bits((STATIC_TREES << 1) + last as u32, 3);
                Self::compress_block(
                    &mut self.bw,
                    &self.sym_buf[..syms_end],
                    &TABLES.static_ltree,
                    &TABLES.static_dtree,
                );
            }
            _ => {
                self.bw.send_bits((DYN_TREES << 1) + last as u32, 3);
                // send_all_trees
                let (lcodes, dcodes, blcodes) = (l_max + 1, d_max + 1, max_blindex + 1);
                self.bw.send_bits((lcodes - 257) as u32, 5);
                self.bw.send_bits((dcodes - 1) as u32, 5);
                self.bw.send_bits((blcodes - 4) as u32, 4);
                for &o in &BL_ORDER[..blcodes] {
                    self.bw.send_bits(self.bl_tree[o as usize].dl as u32, 3);
                }
                Self::send_tree(&mut self.bw, &self.dyn_ltree, &self.bl_tree, lcodes - 1);
                Self::send_tree(&mut self.bw, &self.dyn_dtree, &self.bl_tree, dcodes - 1);
                Self::compress_block(
                    &mut self.bw,
                    &self.sym_buf[..syms_end],
                    &self.dyn_ltree,
                    &self.dyn_dtree,
                );
            }
        }
        self.init_block();
        if last {
            self.bw.windup();
        }
    }
}
