//! fts3_unicode.c and fts3_unicode2.c: the `unicode61` tokenizer of
//! FTS3/FTS4 (`remove_diacritics=`, `tokenchars=`, `separators=`) and its
//! Unicode tables (`sqlite3FtsUnicodeIsalnum`, `sqlite3FtsUnicodeFold`,
//! `sqlite3FtsUnicodeIsdiacritic`).
//!
//! Self-contained (the FTS5 tables live behind the `fts5` feature, and
//! differ). The codepoint arithmetic follows the C code's `unsigned` /
//! `int` conversions, so invalid UTF-8 tokenizes exactly as in SQLite.

use super::tokenizer::{Fts3Token, Fts3Tokenizer, Fts3TokenizerCursor};
use crate::error::Result;
use alloc::boxed::Box;
use alloc::vec::Vec;

/// `fts3Utf8Trans1`.
const UTF8_TRANS1: [u8; 64] = [
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
    0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f,
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x00, 0x01, 0x02, 0x03, 0x00, 0x01, 0x00, 0x00,
];

/// `FTS3_READ_UTF8`: the codepoint at `z[*i]` (advancing `*i`), with the
/// C macro's handling of invalid sequences (unsigned wrapping included).
pub(crate) fn read_utf8(z: &[u8], i: &mut usize) -> u32 {
    let mut c = u32::from(z[*i]);
    *i += 1;
    if c >= 0xc0 {
        c = u32::from(UTF8_TRANS1[(c - 0xc0) as usize]);
        while *i < z.len() && (z[*i] & 0xc0) == 0x80 {
            c = (c << 6).wrapping_add(u32::from(0x3f & z[*i]));
            *i += 1;
        }
        if c < 0x80 || (c & 0xFFFF_F800) == 0xD800 || (c & 0xFFFF_FFFE) == 0xFFFE {
            c = 0xFFFD;
        }
    }
    c
}

/// `FTS3_WRITE_UTF8` of the `int` `c` (a negative value compares below
/// 0x80, as in C).
fn write_utf8(out: &mut Vec<u8>, c: i32) {
    if c < 0x80 {
        out.push((c & 0xFF) as u8);
    } else if c < 0x800 {
        out.push(0xC0 + ((c >> 6) & 0x1F) as u8);
        out.push(0x80 + (c & 0x3F) as u8);
    } else if c < 0x10000 {
        out.push(0xE0 + ((c >> 12) & 0x0F) as u8);
        out.push(0x80 + ((c >> 6) & 0x3F) as u8);
        out.push(0x80 + (c & 0x3F) as u8);
    } else {
        out.push(0xF0 + ((c >> 18) & 0x07) as u8);
        out.push(0x80 + ((c >> 12) & 0x3F) as u8);
        out.push(0x80 + ((c >> 6) & 0x3F) as u8);
        out.push(0x80 + (c & 0x3F) as u8);
    }
}

/// `unicode_tokenizer`.
#[derive(Debug)]
pub(crate) struct UnicodeTokenizer {
    /// `eRemoveDiacritic`.
    e_remove_diacritic: i32,
    /// `aiException`: sorted.
    ai_exception: Vec<i32>,
}

impl UnicodeTokenizer {
    /// `unicodeAddExceptions`.
    fn add_exceptions(&mut self, b_alnum: bool, z: &[u8]) {
        let mut i = 0;
        while i < z.len() {
            let i_code = read_utf8(z, &mut i) as i32;
            if unicode_isalnum(i_code) != b_alnum && !unicode_isdiacritic(i_code) {
                let n = self
                    .ai_exception
                    .iter()
                    .take_while(|&&a| a < i_code)
                    .count();
                self.ai_exception.insert(n, i_code);
            }
        }
    }

    /// `unicodeIsException`.
    fn is_exception(&self, i_code: i32) -> bool {
        let a = &self.ai_exception;
        if a.is_empty() {
            return false;
        }
        let mut lo = 0i32;
        let mut hi = a.len() as i32 - 1;
        while hi >= lo {
            let t = (hi + lo) / 2;
            let v = a[t as usize];
            if i_code == v {
                return true;
            } else if i_code > v {
                lo = t + 1;
            } else {
                hi = t - 1;
            }
        }
        false
    }

    /// `unicodeIsAlnum`.
    fn is_alnum(&self, i_code: i32) -> bool {
        unicode_isalnum(i_code) ^ self.is_exception(i_code)
    }
}

/// `unicodeCreate`: `Err(())` on an unrecognized argument.
pub(crate) fn unicode_create(args: &[&[u8]]) -> core::result::Result<UnicodeTokenizer, ()> {
    let mut p = UnicodeTokenizer {
        e_remove_diacritic: 1,
        ai_exception: Vec::new(),
    };
    for &a in args {
        // The argument as a C string.
        let z = match a.iter().position(|&c| c == 0) {
            Some(i) => &a[..i],
            None => a,
        };
        if z == b"remove_diacritics=1" {
            p.e_remove_diacritic = 1;
        } else if z == b"remove_diacritics=0" {
            p.e_remove_diacritic = 0;
        } else if z == b"remove_diacritics=2" {
            p.e_remove_diacritic = 2;
        } else if z.starts_with(b"tokenchars=") {
            p.add_exceptions(true, &z[11..]);
        } else if z.starts_with(b"separators=") {
            p.add_exceptions(false, &z[11..]);
        } else {
            return Err(());
        }
    }
    Ok(p)
}

/// `unicode_cursor`.
struct UnicodeCursor<'a> {
    p: &'a UnicodeTokenizer,
    a_input: &'a [u8],
    i_off: usize,
    i_token: i32,
}

impl Fts3Tokenizer for UnicodeTokenizer {
    fn open<'a>(&'a self, input: &'a [u8]) -> Result<Box<dyn Fts3TokenizerCursor + 'a>> {
        Ok(Box::new(UnicodeCursor {
            p: self,
            a_input: input,
            i_off: 0,
            i_token: 0,
        }))
    }
}

impl Fts3TokenizerCursor for UnicodeCursor<'_> {
    /// `unicodeNext`.
    fn next(&mut self, tok: &mut Fts3Token) -> Result<bool> {
        let a = self.a_input;
        let z_term = a.len();
        let mut z = self.i_off;
        let mut z_start = z;
        let mut i_code: u32 = 0;
        // Skip the delimiters before the next token.
        while z < z_term {
            i_code = read_utf8(a, &mut z);
            if self.p.is_alnum(i_code as i32) {
                break;
            }
            z_start = z;
        }
        if z_start >= z_term {
            return Ok(false);
        }
        tok.token.clear();
        let z_end;
        loop {
            // Write the folded case of the last character read.
            let e = z;
            let i_out = unicode_fold(i_code as i32, self.p.e_remove_diacritic);
            if i_out != 0 {
                write_utf8(&mut tok.token, i_out);
            }
            if z >= z_term {
                z_end = e;
                break;
            }
            i_code = read_utf8(a, &mut z);
            if !(self.p.is_alnum(i_code as i32) || unicode_isdiacritic(i_code as i32)) {
                z_end = e;
                break;
            }
        }
        self.i_off = z;
        tok.i_start = z_start as i32;
        tok.i_end = z_end as i32;
        tok.i_pos = self.i_token;
        self.i_token += 1;
        Ok(true)
    }
}

/// `sqlite3FtsUnicodeIsalnum`.
pub(crate) fn unicode_isalnum(c: i32) -> bool {
    const A_ASCII: [u32; 4] = [0xFFFF_FFFF, 0xFC00_FFFF, 0xF800_0001, 0xF800_0001];
    let u = c as u32;
    if u < 128 {
        (A_ASCII[(u >> 5) as usize] & (1u32 << (u & 0x1F))) == 0
    } else if u < (1 << 22) {
        let key = (u << 10) | 0x3FF;
        let mut i_res = 0usize;
        let mut hi = A_ALNUM_ENTRY.len() as i32 - 1;
        let mut lo = 0i32;
        while hi >= lo {
            let t = (hi + lo) / 2;
            if key >= A_ALNUM_ENTRY[t as usize] {
                i_res = t as usize;
                lo = t + 1;
            } else {
                hi = t - 1;
            }
        }
        let e = A_ALNUM_ENTRY[i_res];
        u >= (e >> 10) + (e & 0x3FF)
    } else {
        true
    }
}

/// `remove_diacritic`.
fn remove_diacritic(c: i32, b_complex: bool) -> i32 {
    let key = ((c as u32) << 3) | 0x7;
    let mut i_res = 0usize;
    let mut hi = A_DIA.len() as i32 - 1;
    let mut lo = 0i32;
    while hi >= lo {
        let t = (hi + lo) / 2;
        if key >= u32::from(A_DIA[t as usize]) {
            i_res = t as usize;
            lo = t + 1;
        } else {
            hi = t - 1;
        }
    }
    if !b_complex && (A_CHAR[i_res] & 0x80) != 0 {
        return c;
    }
    let d = i32::from(A_DIA[i_res]);
    if c > (d >> 3) + (d & 0x07) {
        c
    } else {
        i32::from(A_CHAR[i_res] & 0x7F)
    }
}

/// `sqlite3FtsUnicodeIsdiacritic`.
pub(crate) fn unicode_isdiacritic(c: i32) -> bool {
    let mask0: u32 = 0x0802_9FDF;
    let mask1: u32 = 0x0003_61F8;
    if !(768..=817).contains(&c) {
        return false;
    }
    if c < 768 + 32 {
        mask0 & (1u32 << (c - 768)) != 0
    } else {
        mask1 & (1u32 << (c - 768 - 32)) != 0
    }
}

/// `sqlite3FtsUnicodeFold`.
pub(crate) fn unicode_fold(c: i32, e_remove_diacritic: i32) -> i32 {
    let mut ret = c;
    if c < 128 {
        if (b'A' as i32..=b'Z' as i32).contains(&c) {
            ret = c + (b'a' - b'A') as i32;
        }
    } else if c < 65536 {
        let mut hi = A_FOLD_ENTRY.len() as i32 - 1;
        let mut lo = 0i32;
        let mut i_res = -1i32;
        while hi >= lo {
            let t = (hi + lo) / 2;
            let cmp = c - i32::from(A_FOLD_ENTRY[t as usize].0);
            if cmp >= 0 {
                i_res = t;
                lo = t + 1;
            } else {
                hi = t - 1;
            }
        }
        let (i_code, flags, n_range) = A_FOLD_ENTRY[i_res.max(0) as usize];
        let (i_code, flags, n_range) = (i32::from(i_code), i32::from(flags), i32::from(n_range));
        if c < i_code + n_range && 0 == (0x01 & flags & (i_code ^ c)) {
            ret = (c + i32::from(AI_OFF[(flags >> 1) as usize])) & 0x0000_FFFF;
        }
        if e_remove_diacritic != 0 {
            ret = remove_diacritic(ret, e_remove_diacritic == 2);
        }
    } else if (66560..66600).contains(&c) {
        ret = c + 40;
    }
    ret
}

// ---------------------------------------------------------------------------
// Tables of fts3_unicode2.c (machine generated there).
// ---------------------------------------------------------------------------

/// `aEntry` of `sqlite3FtsUnicodeIsalnum`: ranges of codepoints that are
/// not letters or numbers, `(first << 10) + count`.
const A_ALNUM_ENTRY: [u32; 406] = [
    0x00000030, 0x0000E807, 0x00016C06, 0x0001EC2F, 0x0002AC07, 0x0002D001, 0x0002D803, 0x0002EC01,
    0x0002FC01, 0x00035C01, 0x0003DC01, 0x000B0804, 0x000B480E, 0x000B9407, 0x000BB401, 0x000BBC81,
    0x000DD401, 0x000DF801, 0x000E1002, 0x000E1C01, 0x000FD801, 0x00120808, 0x00156806, 0x00162402,
    0x00163C01, 0x00164437, 0x0017CC02, 0x00180005, 0x00181816, 0x00187802, 0x00192C15, 0x0019A804,
    0x0019C001, 0x001B5001, 0x001B580F, 0x001B9C07, 0x001BF402, 0x001C000E, 0x001C3C01, 0x001C4401,
    0x001CC01B, 0x001E980B, 0x001FAC09, 0x001FD804, 0x00205804, 0x00206C09, 0x00209403, 0x0020A405,
    0x0020C00F, 0x00216403, 0x00217801, 0x0023901B, 0x00240004, 0x0024E803, 0x0024F812, 0x00254407,
    0x00258804, 0x0025C001, 0x00260403, 0x0026F001, 0x0026F807, 0x00271C02, 0x00272C03, 0x00275C01,
    0x00278802, 0x0027C802, 0x0027E802, 0x00280403, 0x0028F001, 0x0028F805, 0x00291C02, 0x00292C03,
    0x00294401, 0x0029C002, 0x0029D401, 0x002A0403, 0x002AF001, 0x002AF808, 0x002B1C03, 0x002B2C03,
    0x002B8802, 0x002BC002, 0x002C0403, 0x002CF001, 0x002CF807, 0x002D1C02, 0x002D2C03, 0x002D5802,
    0x002D8802, 0x002DC001, 0x002E0801, 0x002EF805, 0x002F1803, 0x002F2804, 0x002F5C01, 0x002FCC08,
    0x00300403, 0x0030F807, 0x00311803, 0x00312804, 0x00315402, 0x00318802, 0x0031FC01, 0x00320802,
    0x0032F001, 0x0032F807, 0x00331803, 0x00332804, 0x00335402, 0x00338802, 0x00340802, 0x0034F807,
    0x00351803, 0x00352804, 0x00355C01, 0x00358802, 0x0035E401, 0x00360802, 0x00372801, 0x00373C06,
    0x00375801, 0x00376008, 0x0037C803, 0x0038C401, 0x0038D007, 0x0038FC01, 0x00391C09, 0x00396802,
    0x003AC401, 0x003AD006, 0x003AEC02, 0x003B2006, 0x003C041F, 0x003CD00C, 0x003DC417, 0x003E340B,
    0x003E6424, 0x003EF80F, 0x003F380D, 0x0040AC14, 0x00412806, 0x00415804, 0x00417803, 0x00418803,
    0x00419C07, 0x0041C404, 0x0042080C, 0x00423C01, 0x00426806, 0x0043EC01, 0x004D740C, 0x004E400A,
    0x00500001, 0x0059B402, 0x005A0001, 0x005A6C02, 0x005BAC03, 0x005C4803, 0x005CC805, 0x005D4802,
    0x005DC802, 0x005ED023, 0x005F6004, 0x005F7401, 0x0060000F, 0x0062A401, 0x0064800C, 0x0064C00C,
    0x00650001, 0x00651002, 0x0066C011, 0x00672002, 0x00677822, 0x00685C05, 0x00687802, 0x0069540A,
    0x0069801D, 0x0069FC01, 0x006A8007, 0x006AA006, 0x006C0005, 0x006CD011, 0x006D6823, 0x006E0003,
    0x006E840D, 0x006F980E, 0x006FF004, 0x00709014, 0x0070EC05, 0x0071F802, 0x00730008, 0x00734019,
    0x0073B401, 0x0073C803, 0x00770027, 0x0077F004, 0x007EF401, 0x007EFC03, 0x007F3403, 0x007F7403,
    0x007FB403, 0x007FF402, 0x00800065, 0x0081A806, 0x0081E805, 0x00822805, 0x0082801A, 0x00834021,
    0x00840002, 0x00840C04, 0x00842002, 0x00845001, 0x00845803, 0x00847806, 0x00849401, 0x00849C01,
    0x0084A401, 0x0084B801, 0x0084E802, 0x00850005, 0x00852804, 0x00853C01, 0x00864264, 0x00900027,
    0x0091000B, 0x0092704E, 0x00940200, 0x009C0475, 0x009E53B9, 0x00AD400A, 0x00B39406, 0x00B3BC03,
    0x00B3E404, 0x00B3F802, 0x00B5C001, 0x00B5FC01, 0x00B7804F, 0x00B8C00C, 0x00BA001A, 0x00BA6C59,
    0x00BC00D6, 0x00BFC00C, 0x00C00005, 0x00C02019, 0x00C0A807, 0x00C0D802, 0x00C0F403, 0x00C26404,
    0x00C28001, 0x00C3EC01, 0x00C64002, 0x00C6580A, 0x00C70024, 0x00C8001F, 0x00C8A81E, 0x00C94001,
    0x00C98020, 0x00CA2827, 0x00CB003F, 0x00CC0100, 0x01370040, 0x02924037, 0x0293F802, 0x02983403,
    0x0299BC10, 0x029A7C01, 0x029BC008, 0x029C0017, 0x029C8002, 0x029E2402, 0x02A00801, 0x02A01801,
    0x02A02C01, 0x02A08C09, 0x02A0D804, 0x02A1D004, 0x02A20002, 0x02A2D011, 0x02A33802, 0x02A38012,
    0x02A3E003, 0x02A4980A, 0x02A51C0D, 0x02A57C01, 0x02A60004, 0x02A6CC1B, 0x02A77802, 0x02A8A40E,
    0x02A90C01, 0x02A93002, 0x02A97004, 0x02A9DC03, 0x02A9EC01, 0x02AAC001, 0x02AAC803, 0x02AADC02,
    0x02AAF802, 0x02AB0401, 0x02AB7802, 0x02ABAC07, 0x02ABD402, 0x02AF8C0B, 0x03600001, 0x036DFC02,
    0x036FFC02, 0x037FFC01, 0x03EC7801, 0x03ECA401, 0x03EEC810, 0x03F4F802, 0x03F7F002, 0x03F8001A,
    0x03F88007, 0x03F8C023, 0x03F95013, 0x03F9A004, 0x03FBFC01, 0x03FC040F, 0x03FC6807, 0x03FCEC06,
    0x03FD6C0B, 0x03FF8007, 0x03FFA007, 0x03FFE405, 0x04040003, 0x0404DC09, 0x0405E411, 0x0406400C,
    0x0407402E, 0x040E7C01, 0x040F4001, 0x04215C01, 0x04247C01, 0x0424FC01, 0x04280403, 0x04281402,
    0x04283004, 0x0428E003, 0x0428FC01, 0x04294009, 0x0429FC01, 0x042CE407, 0x04400003, 0x0440E016,
    0x04420003, 0x0442C012, 0x04440003, 0x04449C0E, 0x04450004, 0x04460003, 0x0446CC0E, 0x04471404,
    0x045AAC0D, 0x0491C004, 0x05BD442E, 0x05BE3C04, 0x074000F6, 0x07440027, 0x0744A4B5, 0x07480046,
    0x074C0057, 0x075B0401, 0x075B6C01, 0x075BEC01, 0x075C5401, 0x075CD401, 0x075D3C01, 0x075DBC01,
    0x075E2401, 0x075EA401, 0x075F0C01, 0x07BBC002, 0x07C0002C, 0x07C0C064, 0x07C2800F, 0x07C2C40E,
    0x07C3040F, 0x07C3440F, 0x07C4401F, 0x07C4C03C, 0x07C5C02B, 0x07C7981D, 0x07C8402B, 0x07C90009,
    0x07C94002, 0x07CC0021, 0x07CCC006, 0x07CCDC46, 0x07CE0014, 0x07CE8025, 0x07CF1805, 0x07CF8011,
    0x07D0003F, 0x07D10001, 0x07D108B6, 0x07D3E404, 0x07D4003E, 0x07D50004, 0x07D54018, 0x07D7EC46,
    0x07D9140B, 0x07DA0046, 0x07DC0074, 0x38000401, 0x38008060, 0x380400F0,
];

/// `aDia` of `remove_diacritic`.
const A_DIA: [u16; 126] = [
    0, 1797, 1848, 1859, 1891, 1928, 1940, 1995, 2024, 2040, 2060, 2110, 2168, 2206, 2264, 2286,
    2344, 2383, 2472, 2488, 2516, 2596, 2668, 2732, 2782, 2842, 2894, 2954, 2984, 3000, 3028, 3336,
    3456, 3696, 3712, 3728, 3744, 3766, 3832, 3896, 3912, 3928, 3944, 3968, 4008, 4040, 4056, 4106,
    4138, 4170, 4202, 4234, 4266, 4296, 4312, 4344, 4408, 4424, 4442, 4472, 4488, 4504, 6148, 6198,
    6264, 6280, 6360, 6429, 6505, 6529, 61448, 61468, 61512, 61534, 61592, 61610, 61642, 61672,
    61688, 61704, 61726, 61784, 61800, 61816, 61836, 61880, 61896, 61914, 61948, 61998, 62062,
    62122, 62154, 62184, 62200, 62218, 62252, 62302, 62364, 62410, 62442, 62478, 62536, 62554,
    62584, 62604, 62640, 62648, 62656, 62664, 62730, 62766, 62830, 62890, 62924, 62974, 63032,
    63050, 63082, 63118, 63182, 63242, 63274, 63310, 63368, 63390,
];

/// `aChar` of `remove_diacritic` (`HIBIT` set: complex removal only).
const A_CHAR: [u8; 126] = [
    0x00, 0x61, 0x63, 0x65, 0x69, 0x6e, 0x6f, 0x75, 0x79, 0x79, 0x61, 0x63, 0x64, 0x65, 0x65, 0x67,
    0x68, 0x69, 0x6a, 0x6b, 0x6c, 0x6e, 0x6f, 0x72, 0x73, 0x74, 0x75, 0x75, 0x77, 0x79, 0x7a, 0x6f,
    0x75, 0x61, 0x69, 0x6f, 0x75, 0xf5, 0xe1, 0x67, 0x6b, 0x6f, 0xef, 0x6a, 0x67, 0x6e, 0xe1, 0x61,
    0x65, 0x69, 0x6f, 0x72, 0x75, 0x73, 0x74, 0x68, 0x61, 0x65, 0xef, 0x6f, 0xef, 0x79, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x61, 0x62, 0xe3, 0x64, 0x64, 0xe5, 0x65, 0xe5, 0x66, 0x67,
    0x68, 0x68, 0x69, 0xe9, 0x6b, 0x6c, 0xec, 0x6c, 0x6d, 0x6e, 0xef, 0x70, 0x72, 0xf2, 0x72, 0x73,
    0xf3, 0x74, 0x75, 0xf5, 0x76, 0x77, 0x77, 0x78, 0x79, 0x7a, 0x68, 0x74, 0x77, 0x79, 0x61, 0xe1,
    0xe1, 0xe1, 0x65, 0xe5, 0xe5, 0x69, 0x6f, 0xef, 0xef, 0xef, 0x75, 0xf5, 0xf5, 0x79,
];

/// `aEntry` of `sqlite3FtsUnicodeFold`: `(iCode, flags, nRange)`.
const A_FOLD_ENTRY: [(u16, u8, u8); 163] = [
    (65, 14, 26),
    (181, 64, 1),
    (192, 14, 23),
    (216, 14, 7),
    (256, 1, 48),
    (306, 1, 6),
    (313, 1, 16),
    (330, 1, 46),
    (376, 116, 1),
    (377, 1, 6),
    (383, 104, 1),
    (385, 50, 1),
    (386, 1, 4),
    (390, 44, 1),
    (391, 0, 1),
    (393, 42, 2),
    (395, 0, 1),
    (398, 32, 1),
    (399, 38, 1),
    (400, 40, 1),
    (401, 0, 1),
    (403, 42, 1),
    (404, 46, 1),
    (406, 52, 1),
    (407, 48, 1),
    (408, 0, 1),
    (412, 52, 1),
    (413, 54, 1),
    (415, 56, 1),
    (416, 1, 6),
    (422, 60, 1),
    (423, 0, 1),
    (425, 60, 1),
    (428, 0, 1),
    (430, 60, 1),
    (431, 0, 1),
    (433, 58, 2),
    (435, 1, 4),
    (439, 62, 1),
    (440, 0, 1),
    (444, 0, 1),
    (452, 2, 1),
    (453, 0, 1),
    (455, 2, 1),
    (456, 0, 1),
    (458, 2, 1),
    (459, 1, 18),
    (478, 1, 18),
    (497, 2, 1),
    (498, 1, 4),
    (502, 122, 1),
    (503, 134, 1),
    (504, 1, 40),
    (544, 110, 1),
    (546, 1, 18),
    (570, 70, 1),
    (571, 0, 1),
    (573, 108, 1),
    (574, 68, 1),
    (577, 0, 1),
    (579, 106, 1),
    (580, 28, 1),
    (581, 30, 1),
    (582, 1, 10),
    (837, 36, 1),
    (880, 1, 4),
    (886, 0, 1),
    (902, 18, 1),
    (904, 16, 3),
    (908, 26, 1),
    (910, 24, 2),
    (913, 14, 17),
    (931, 14, 9),
    (962, 0, 1),
    (975, 4, 1),
    (976, 140, 1),
    (977, 142, 1),
    (981, 146, 1),
    (982, 144, 1),
    (984, 1, 24),
    (1008, 136, 1),
    (1009, 138, 1),
    (1012, 130, 1),
    (1013, 128, 1),
    (1015, 0, 1),
    (1017, 152, 1),
    (1018, 0, 1),
    (1021, 110, 3),
    (1024, 34, 16),
    (1040, 14, 32),
    (1120, 1, 34),
    (1162, 1, 54),
    (1216, 6, 1),
    (1217, 1, 14),
    (1232, 1, 88),
    (1329, 22, 38),
    (4256, 66, 38),
    (4295, 66, 1),
    (4301, 66, 1),
    (7680, 1, 150),
    (7835, 132, 1),
    (7838, 96, 1),
    (7840, 1, 96),
    (7944, 150, 8),
    (7960, 150, 6),
    (7976, 150, 8),
    (7992, 150, 8),
    (8008, 150, 6),
    (8025, 151, 8),
    (8040, 150, 8),
    (8072, 150, 8),
    (8088, 150, 8),
    (8104, 150, 8),
    (8120, 150, 2),
    (8122, 126, 2),
    (8124, 148, 1),
    (8126, 100, 1),
    (8136, 124, 4),
    (8140, 148, 1),
    (8152, 150, 2),
    (8154, 120, 2),
    (8168, 150, 2),
    (8170, 118, 2),
    (8172, 152, 1),
    (8184, 112, 2),
    (8186, 114, 2),
    (8188, 148, 1),
    (8486, 98, 1),
    (8490, 92, 1),
    (8491, 94, 1),
    (8498, 12, 1),
    (8544, 8, 16),
    (8579, 0, 1),
    (9398, 10, 26),
    (11264, 22, 47),
    (11360, 0, 1),
    (11362, 88, 1),
    (11363, 102, 1),
    (11364, 90, 1),
    (11367, 1, 6),
    (11373, 84, 1),
    (11374, 86, 1),
    (11375, 80, 1),
    (11376, 82, 1),
    (11378, 0, 1),
    (11381, 0, 1),
    (11390, 78, 2),
    (11392, 1, 100),
    (11499, 1, 4),
    (11506, 0, 1),
    (42560, 1, 46),
    (42624, 1, 24),
    (42786, 1, 14),
    (42802, 1, 62),
    (42873, 1, 4),
    (42877, 76, 1),
    (42878, 1, 10),
    (42891, 0, 1),
    (42893, 74, 1),
    (42896, 1, 4),
    (42912, 1, 10),
    (42922, 72, 1),
    (65313, 14, 26),
];

/// `aiOff` of `sqlite3FtsUnicodeFold`.
const AI_OFF: [u16; 77] = [
    1, 2, 8, 15, 16, 26, 28, 32, 37, 38, 40, 48, 63, 64, 69, 71, 79, 80, 116, 202, 203, 205, 206,
    207, 209, 210, 211, 213, 214, 217, 218, 219, 775, 7264, 10792, 10795, 23228, 23256, 30204,
    54721, 54753, 54754, 54756, 54787, 54793, 54809, 57153, 57274, 57921, 58019, 58363, 61722,
    65268, 65341, 65373, 65406, 65408, 65410, 65415, 65424, 65436, 65439, 65450, 65462, 65472,
    65476, 65478, 65480, 65482, 65488, 65506, 65511, 65514, 65521, 65527, 65528, 65529,
];

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn toks(t: &UnicodeTokenizer, s: &[u8]) -> Vec<(Vec<u8>, i32, i32, i32)> {
        let mut c = t.open(s).unwrap();
        let mut tok = Fts3Token::default();
        let mut out = Vec::new();
        while c.next(&mut tok).unwrap() {
            out.push((tok.token.clone(), tok.i_start, tok.i_end, tok.i_pos));
        }
        out
    }

    #[test]
    fn unicode61_basic() {
        let t = unicode_create(&[b"tokenchars=-", b"remove_diacritics=2"]).unwrap();
        assert_eq!(
            toks(&t, "a-b élan Ä".as_bytes()),
            vec![
                (b"a-b".to_vec(), 0, 3, 0),
                (b"elan".to_vec(), 4, 9, 1),
                (b"a".to_vec(), 10, 12, 2)
            ]
        );
        assert!(unicode_create(&[b"bad"]).is_err());
        assert!(unicode_create(&[b"remove_diacritics=3"]).is_err());
        let t = unicode_create(&[b"separators=x"]).unwrap();
        assert_eq!(toks(&t, b"axb").len(), 2);
    }

    #[test]
    fn tables() {
        assert!(unicode_isalnum('a' as i32));
        assert!(!unicode_isalnum(' ' as i32));
        assert!(unicode_isalnum(0xE9));
        assert!(!unicode_isalnum(0x2000));
        assert_eq!(unicode_fold(0xC9, 0), 0xE9);
        assert_eq!(unicode_fold(0xC9, 1), 'e' as i32);
        assert!(unicode_isdiacritic(0x301));
    }
}
