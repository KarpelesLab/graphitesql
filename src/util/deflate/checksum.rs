//! CRC-32 (ISO-HDLC, the zip / gzip / PNG one) and Adler-32 (the zlib
//! wrapper's), with zlib's `crc32()` / `adler32()` calling conventions.

/// The reflected CRC-32 table for polynomial 0xEDB88320, built at compile time.
const CRC_TABLE: [[u32; 256]; 4] = {
    let mut t = [[0u32; 256]; 4];
    let mut n = 0;
    while n < 256 {
        let mut c = n as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        t[0][n] = c;
        n += 1;
    }
    // Slicing-by-4 tables.
    let mut n = 0;
    while n < 256 {
        let mut c = t[0][n];
        let mut k = 1;
        while k < 4 {
            c = t[0][(c & 0xff) as usize] ^ (c >> 8);
            t[k][n] = c;
            k += 1;
        }
        n += 1;
    }
    t
};

/// Update a running CRC-32 with `data` (zlib's `crc32(crc, buf, len)`; start
/// from 0).
pub fn crc32(crc: u32, data: &[u8]) -> u32 {
    let mut c = !crc;
    let (chunks, rest) = data.as_chunks::<4>();
    for w in chunks {
        c ^= u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
        c = CRC_TABLE[3][(c & 0xff) as usize]
            ^ CRC_TABLE[2][((c >> 8) & 0xff) as usize]
            ^ CRC_TABLE[1][((c >> 16) & 0xff) as usize]
            ^ CRC_TABLE[0][(c >> 24) as usize];
    }
    for &b in rest {
        c = CRC_TABLE[0][((c ^ b as u32) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}

const BASE: u32 = 65521;
const NMAX: usize = 5552;

/// Update a running Adler-32 with `data` (zlib's `adler32(adler, buf, len)`;
/// start from 1).
pub fn adler32(adler: u32, data: &[u8]) -> u32 {
    let mut a = adler & 0xffff;
    let mut b = (adler >> 16) & 0xffff;
    for chunk in data.chunks(NMAX) {
        for &x in chunk {
            a += x as u32;
            b += a;
        }
        a %= BASE;
        b %= BASE;
    }
    a | (b << 16)
}
