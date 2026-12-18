//! The ZIP archive records SQLite's `zipfile` extension (ext/misc/zipfile.c)
//! reads and writes: local file headers, central directory records, the end
//! of central directory record, the extended-timestamp extra field, the
//! MS-DOS date/time conversions and the `mode` parsing — byte-for-byte as
//! zipfile.c does. Pure `core` + `alloc`; the `zipfile` virtual table and
//! the `zipfile()` aggregate build on it.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// `S_IFDIR`.
pub const S_IFDIR: u32 = 0o040000;
/// `S_IFREG`.
pub const S_IFREG: u32 = 0o100000;
/// `S_IFLNK`.
pub const S_IFLNK: u32 = 0o120000;

/// `ZIPFILE_MX_NAME`: the longest entry name.
pub const MX_NAME: usize = 250;
/// `ZIPFILE_MX_ENTRY`: the most entries (no zip64).
pub const MX_ENTRY: usize = 65535;

/// `ZIPFILE_EXTRA_TIMESTAMP`.
pub const EXTRA_TIMESTAMP: u16 = 0x5455;
/// `ZIPFILE_NEWENTRY_MADEBY`: unix, pkzip 3.0.
pub const NEWENTRY_MADEBY: u16 = (3 << 8) + 30;
/// `ZIPFILE_NEWENTRY_REQUIRED`.
pub const NEWENTRY_REQUIRED: u16 = 20;
/// `ZIPFILE_NEWENTRY_FLAGS`: UTF-8 names.
pub const NEWENTRY_FLAGS: u16 = 0x800;
/// `ZIPFILE_SIGNATURE_CDS`.
pub const SIGNATURE_CDS: u32 = 0x0201_4b50;
/// `ZIPFILE_SIGNATURE_LFH`.
pub const SIGNATURE_LFH: u32 = 0x0403_4b50;
/// `ZIPFILE_SIGNATURE_EOCD`.
pub const SIGNATURE_EOCD: u32 = 0x0605_4b50;
/// `ZIPFILE_LFH_FIXED_SZ`.
pub const LFH_FIXED_SZ: usize = 30;
/// `ZIPFILE_EOCD_FIXED_SZ`.
pub const EOCD_FIXED_SZ: usize = 22;
/// `ZIPFILE_CDS_FIXED_SZ`.
pub const CDS_FIXED_SZ: usize = 46;
/// `ZIPFILE_CDS_NFILE_OFF`.
pub const CDS_NFILE_OFF: usize = 28;
/// `ZIPFILE_CDS_SZCOMPRESSED_OFF`.
pub const CDS_SZCOMPRESSED_OFF: usize = 20;
/// `ZIPFILE_BUFFER_SIZE`: how much of the archive's tail is searched for
/// the end-of-central-directory record.
pub const BUFFER_SIZE: usize = 200 * 1024;

/// `zipfileGetU16`.
pub fn get_u16(a: &[u8]) -> u16 {
    u16::from_le_bytes([a[0], a[1]])
}

/// `zipfileGetU32`.
pub fn get_u32(a: &[u8]) -> u32 {
    u32::from_le_bytes([a[0], a[1], a[2], a[3]])
}

fn put16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

/// `ZipfileEOCD`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Eocd {
    /// `iDisk`.
    pub disk: u16,
    /// `iFirstDisk`.
    pub first_disk: u16,
    /// `nEntry`.
    pub n_entry: u16,
    /// `nEntryTotal`.
    pub n_entry_total: u16,
    /// `nSize`: the central directory's size.
    pub n_size: u32,
    /// `iOffset`: the central directory's offset.
    pub offset: u32,
}

/// `ZipfileCDS`: a central directory record (the name included).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cds {
    /// `iVersionMadeBy`.
    pub version_made_by: u16,
    /// `iVersionExtract`.
    pub version_extract: u16,
    /// `flags`.
    pub flags: u16,
    /// `iCompression`: 0 (stored) or 8 (deflate).
    pub compression: u16,
    /// `mTime` (MS-DOS).
    pub m_time: u16,
    /// `mDate` (MS-DOS).
    pub m_date: u16,
    /// `crc32` of the uncompressed data.
    pub crc32: u32,
    /// `szCompressed`.
    pub sz_compressed: u32,
    /// `szUncompressed`.
    pub sz_uncompressed: u32,
    /// `nFile`.
    pub n_file: u16,
    /// `nExtra`.
    pub n_extra: u16,
    /// `nComment`.
    pub n_comment: u16,
    /// `iDiskStart`.
    pub disk_start: u16,
    /// `iInternalAttr`.
    pub internal_attr: u16,
    /// `iExternalAttr`: the POSIX mode in the upper 16 bits.
    pub external_attr: u32,
    /// `iOffset`: of the local file header.
    pub offset: u32,
    /// `zFile`: the name (`nFile` bytes).
    pub file: Vec<u8>,
}

/// `zipfileReadCDS`: decode the fixed part of a central directory record
/// (`None` on a bad signature). `a` holds at least [`CDS_FIXED_SZ`] bytes.
pub fn read_cds(a: &[u8]) -> Option<Cds> {
    if get_u32(a) != SIGNATURE_CDS {
        return None;
    }
    Some(Cds {
        version_made_by: get_u16(&a[4..]),
        version_extract: get_u16(&a[6..]),
        flags: get_u16(&a[8..]),
        compression: get_u16(&a[10..]),
        m_time: get_u16(&a[12..]),
        m_date: get_u16(&a[14..]),
        crc32: get_u32(&a[16..]),
        sz_compressed: get_u32(&a[20..]),
        sz_uncompressed: get_u32(&a[24..]),
        n_file: get_u16(&a[28..]),
        n_extra: get_u16(&a[30..]),
        n_comment: get_u16(&a[32..]),
        disk_start: get_u16(&a[34..]),
        internal_attr: get_u16(&a[36..]),
        external_attr: get_u32(&a[38..]),
        offset: get_u32(&a[42..]),
        file: Vec::new(),
    })
}

/// The parts of `ZipfileLFH` the reader uses: `(nFile, nExtra)`, or `None`
/// for a bad signature or a name longer than [`MX_NAME`] (`zipfileReadLFH`).
pub fn read_lfh(a: &[u8]) -> Option<(u16, u16)> {
    if get_u32(a) != SIGNATURE_LFH {
        return None;
    }
    let n_file = get_u16(&a[26..]);
    let n_extra = get_u16(&a[28..]);
    if n_file as usize > MX_NAME {
        return None;
    }
    Some((n_file, n_extra))
}

/// `zipfileScanExtra`: the modification time of an extended-timestamp
/// extra field, if there is one.
pub fn scan_extra(extra: &[u8]) -> Option<u32> {
    let mut p = 0;
    let mut ret = None;
    while p + 9 <= extra.len() {
        let id = get_u16(&extra[p..]);
        let n_byte = get_u16(&extra[p + 2..]) as usize;
        p += 4;
        if id == EXTRA_TIMESTAMP && extra[p] & 0x01 != 0 {
            ret = Some(get_u32(&extra[p + 1..]));
        }
        p += n_byte;
    }
    ret
}

/// `zipfileMtime`: the MS-DOS date and time of `cds` as a UNIX time.
pub fn dos_to_unix(cds: &Cds) -> u32 {
    let mut y = 1980 + ((cds.m_date as i32 >> 9) & 0x7F);
    let mut m = (cds.m_date as i32 >> 5) & 0x0F;
    let d = (cds.m_date & 0x1F) as i32;
    let sec = (cds.m_time & 0x1F) as i32 * 2;
    let min = (cds.m_time as i32 >> 5) & 0x3F;
    let hr = (cds.m_time as i32 >> 11) & 0x1F;
    if m <= 2 {
        y -= 1;
        m += 12;
    }
    let x1 = 36525 * (y + 4716) / 100;
    let x2 = 306001 * (m + 1) / 10000;
    let a = y / 100;
    let b = 2 - a + (a / 4);
    let jd_sec = ((x1 + x2 + d + b) as f64 - 1524.5) * 86400.0;
    let jd_sec = jd_sec as i64 + (hr * 3600 + min * 60 + sec) as i64;
    (jd_sec - 24405875i64 * 8640) as u32
}

/// `zipfileMtimeToDos`: set the MS-DOS date and time of `cds` from a UNIX
/// time (clamped to 1980-01-01 00:00:02 like zipfile.c).
pub fn unix_to_dos(cds: &mut Cds, t: u32) {
    if t <= 315_532_800 {
        cds.m_date = 0x0021;
        cds.m_time = 0x0001;
        return;
    }
    let jd: i64 = 2_440_588 + (t / (24 * 60 * 60)) as i64;
    let a = ((jd as f64 - 1_867_216.25) / 36_524.25) as i32;
    let a = (jd + 1 + a as i64 - (a / 4) as i64) as i32;
    let b = a + 1524;
    let c = ((b as f64 - 122.1) / 365.25) as i32;
    let d = (36525 * (c & 32767)) / 100;
    let e = ((b - d) as f64 / 30.6001) as i32;
    let day = b - d - (30.6001 * e as f64) as i32;
    let mon = if e < 14 { e - 1 } else { e - 13 };
    let yr = if mon > 2 { c - 4716 } else { c - 4715 };
    let hr = (t % (24 * 60 * 60)) / (60 * 60);
    let min = (t % (60 * 60)) / 60;
    let sec = t % 60;
    cds.m_date = (day + (mon << 5) + ((yr - 1980) << 9)) as u16;
    cds.m_time = (sec / 2 + (min << 5) + (hr << 11)) as u16;
}

/// The extended-timestamp extra field zipfile.c writes (9 bytes).
fn put_timestamp(out: &mut Vec<u8>, mtime: u32) {
    put16(out, EXTRA_TIMESTAMP);
    put16(out, 5);
    out.push(0x01);
    put32(out, mtime);
}

/// `zipfileSerializeLFH`: append the local file header of a new entry
/// (setting `cds.n_extra` to 9, the timestamp field).
pub fn serialize_lfh(cds: &mut Cds, mtime: u32, out: &mut Vec<u8>) {
    cds.n_extra = 9;
    put32(out, SIGNATURE_LFH);
    put16(out, cds.version_extract);
    put16(out, cds.flags);
    put16(out, cds.compression);
    put16(out, cds.m_time);
    put16(out, cds.m_date);
    put32(out, cds.crc32);
    put32(out, cds.sz_compressed);
    put32(out, cds.sz_uncompressed);
    put16(out, cds.n_file);
    put16(out, cds.n_extra);
    out.extend_from_slice(&cds.file[..cds.n_file as usize]);
    put_timestamp(out, mtime);
}

/// `zipfileSerializeCDS`: append a central directory record. `extra` is the
/// entry's extra field and comment as read from an archive (`aExtra`), or
/// `None` for a new entry (a timestamp field is written).
pub fn serialize_cds(cds: &Cds, extra: Option<&[u8]>, mtime: u32, out: &mut Vec<u8>) {
    let n_extra = if extra.is_none() { 9 } else { cds.n_extra };
    put32(out, SIGNATURE_CDS);
    put16(out, cds.version_made_by);
    put16(out, cds.version_extract);
    put16(out, cds.flags);
    put16(out, cds.compression);
    put16(out, cds.m_time);
    put16(out, cds.m_date);
    put32(out, cds.crc32);
    put32(out, cds.sz_compressed);
    put32(out, cds.sz_uncompressed);
    put16(out, cds.n_file);
    put16(out, n_extra);
    put16(out, cds.n_comment);
    put16(out, cds.disk_start);
    put16(out, cds.internal_attr);
    put32(out, cds.external_attr);
    put32(out, cds.offset);
    out.extend_from_slice(&cds.file[..cds.n_file as usize]);
    match extra {
        Some(x) => {
            let n = cds.n_extra as usize + cds.n_comment as usize;
            out.extend_from_slice(&x[..n.min(x.len())]);
        }
        None => put_timestamp(out, mtime),
    }
}

/// `zipfileSerializeEOCD`.
pub fn serialize_eocd(e: &Eocd, out: &mut Vec<u8>) {
    put32(out, SIGNATURE_EOCD);
    put16(out, e.disk);
    put16(out, e.first_disk);
    put16(out, e.n_entry);
    put16(out, e.n_entry_total);
    put32(out, e.n_size);
    put32(out, e.offset);
    put16(out, 0);
}

/// The search of `zipfileReadEOCD` over the archive's last
/// `min(size, BUFFER_SIZE)` bytes: the record found scanning backwards from
/// 20 bytes before the end, or `None` ("cannot find end of central
/// directory record").
pub fn find_eocd(tail: &[u8]) -> Option<Eocd> {
    let n = tail.len() as i64;
    let mut i = n - 20;
    while i >= 0 {
        let k = i as usize;
        if tail[k] == 0x50 && tail[k + 1] == 0x4b && tail[k + 2] == 0x05 && tail[k + 3] == 0x06 {
            break;
        }
        i -= 1;
    }
    if i < 0 {
        return None;
    }
    let a = &tail[i as usize + 4..];
    Some(Eocd {
        disk: get_u16(a),
        first_disk: get_u16(&a[2..]),
        n_entry: get_u16(&a[4..]),
        n_entry_total: get_u16(&a[6..]),
        n_size: get_u32(&a[8..]),
        offset: get_u32(&a[12..]),
    })
}

/// Why `zipfileGetMode` failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModeError {
    /// "zipfile: mode does not match data" (`SQLITE_CONSTRAINT`).
    Mismatch,
    /// "zipfile: parse error in mode: %s" (`SQLITE_ERROR`).
    Parse(String),
}

impl ModeError {
    /// The error message.
    pub fn message(&self) -> String {
        match self {
            ModeError::Mismatch => String::from("zipfile: mode does not match data"),
            ModeError::Parse(z) => format!("zipfile: parse error in mode: {z}"),
        }
    }
}

/// `zipfileGetMode`: the mode of a new entry from the `mode` value — its
/// text (`None` for NULL) and `sqlite3_value_int()` — checked against
/// whether the entry is a directory.
pub fn get_mode(text: Option<&[u8]>, int_value: i32, is_dir: bool) -> Result<u32, ModeError> {
    let mode = match text {
        None => {
            if is_dir {
                S_IFDIR + 0o755
            } else {
                S_IFREG + 0o644
            }
        }
        Some(z) if z.first().is_some_and(u8::is_ascii_digit) => int_value as u32,
        Some(z) => {
            let zs = z.iter().position(|&c| c == 0).map_or(z, |n| &z[..n]);
            let err = || ModeError::Parse(String::from_utf8_lossy(zs).into_owned());
            if zs.len() != 10 {
                return Err(err());
            }
            let mut mode = match zs[0] {
                b'-' => S_IFREG,
                b'd' => S_IFDIR,
                b'l' => S_IFLNK,
                _ => return Err(err()),
            };
            let template = b"-rwxrwxrwx";
            for i in 1..10 {
                if zs[i] == template[i] {
                    mode |= 1 << (9 - i);
                } else if zs[i] != b'-' {
                    return Err(err());
                }
            }
            mode
        }
    };
    if ((mode & S_IFDIR) == 0) == is_dir {
        return Err(ModeError::Mismatch);
    }
    Ok(mode)
}

/// `zipfileComparePath`: whether two paths are equal ignoring one trailing
/// `/` on either.
pub fn same_path(a: &[u8], b: &[u8]) -> bool {
    let a = a.iter().position(|&c| c == 0).map_or(a, |n| &a[..n]);
    let a = a.strip_suffix(b"/").unwrap_or(a);
    let b = b.strip_suffix(b"/").unwrap_or(b);
    a == b
}

/// The JSON text of `zipfile_cds()` for a record.
pub fn cds_json(p: &Cds) -> String {
    format!(
        "{{\"version-made-by\" : {}, \"version-to-extract\" : {}, \"flags\" : {}, \
         \"compression\" : {}, \"time\" : {}, \"date\" : {}, \"crc32\" : {}, \
         \"compressed-size\" : {}, \"uncompressed-size\" : {}, \"file-name-length\" : {}, \
         \"extra-field-length\" : {}, \"file-comment-length\" : {}, \
         \"disk-number-start\" : {}, \"internal-attr\" : {}, \"external-attr\" : {}, \
         \"offset\" : {} }}",
        p.version_made_by,
        p.version_extract,
        p.flags,
        p.compression,
        p.m_time,
        p.m_date,
        p.crc32,
        p.sz_compressed,
        p.sz_uncompressed,
        p.n_file,
        p.n_extra,
        p.n_comment,
        p.disk_start,
        p.internal_attr,
        p.external_attr,
        p.offset
    )
}

/// A new entry's central directory record (the `zipfileUpdate` /
/// `zipfileStep` assembly): name, compression method, UNIX mtime, CRC,
/// sizes, mode and local-header offset.
#[allow(clippy::too_many_arguments)]
pub fn new_cds(
    name: &[u8],
    method: u16,
    mtime: u32,
    crc: u32,
    sz_compressed: u32,
    sz_uncompressed: u32,
    mode: u32,
    offset: u32,
) -> Cds {
    let mut c = Cds {
        version_made_by: NEWENTRY_MADEBY,
        version_extract: NEWENTRY_REQUIRED,
        flags: NEWENTRY_FLAGS,
        compression: method,
        crc32: crc,
        sz_compressed,
        sz_uncompressed,
        external_attr: mode << 16,
        offset,
        n_file: name.len() as u16,
        file: name.to_vec(),
        ..Cds::default()
    };
    unix_to_dos(&mut c, mtime);
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dos_time_round_trip() {
        for t in [315_532_802u32, 1_000_000_000, 1_700_000_000, 2_000_000_001] {
            let mut c = Cds::default();
            unix_to_dos(&mut c, t);
            assert_eq!(dos_to_unix(&c), t & !1);
        }
        let mut c = Cds::default();
        unix_to_dos(&mut c, 0);
        assert_eq!((c.m_date, c.m_time), (0x21, 1));
    }

    #[test]
    fn modes() {
        assert_eq!(get_mode(None, 0, true), Ok(S_IFDIR + 0o755));
        assert_eq!(get_mode(Some(b"-rw-r--r--"), 0, false), Ok(S_IFREG + 0o644));
        assert_eq!(get_mode(Some(b"drwxr-xr-x"), 0, true), Ok(S_IFDIR + 0o755));
        assert_eq!(get_mode(Some(b"33188"), 33188, false), Ok(33188));
        assert_eq!(
            get_mode(Some(b"-rw-r--r--"), 0, true),
            Err(ModeError::Mismatch)
        );
        assert!(matches!(
            get_mode(Some(b"xyz"), 0, false),
            Err(ModeError::Parse(_))
        ));
    }
}
