//! Corruption-robustness ("fuzz-style") tests for the readers (roadmap §6).
//!
//! There is no fuzzer dependency (zero-dep crate), so these are ordinary
//! deterministic `#[test]`s that synthesize a large, systematically-enumerated
//! set of *malformed* database files and assert that opening them and running a
//! few queries never **panics**. The reader is allowed to return `Ok` *or*
//! `Err` — what it must never do is index out of bounds, overflow an integer, or
//! otherwise abort the process. For structurally-impossible files we also assert
//! `.is_err()`.
//!
//! Because the crate is `#![forbid(unsafe_code)]` and has no `catch_unwind`-free
//! way to observe a panic in `no_std`, the panic detection here uses
//! `std::panic::catch_unwind` (these tests are `std`-only). A caught panic is
//! turned into a test failure naming the offending corruption, which is what
//! drove the reader fixes that accompany these tests.

#![cfg(feature = "std")]

use graphitesql::Connection;
use std::io::Write;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

/// Every temp file this test process creates lives under a single per-PID
/// directory (`<tmp>/gsql-fuzz-<pid>/`), so cleanup is one `rm -rf` and the
/// `-journal`/`-wal` sidecars can never escape into the shared temp root. The
/// directory is created on first use.
fn fuzz_dir() -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("gsql-fuzz-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&d);
    d
}

/// The campaign's scratch directory, inside [`fuzz_dir`]: removed when the
/// campaign ends, so it must not be shared with the other tests.
fn campaign_dir() -> std::path::PathBuf {
    let d = fuzz_dir().join("campaign");
    let _ = std::fs::create_dir_all(&d);
    d
}

/// Remove a database file together with its `-journal` / `-wal` / `-shm`
/// sidecars (writing a corrupt file can leave a rollback journal or WAL behind).
fn rm_db(p: &str) {
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{p}{suffix}"));
    }
}

/// Build one valid graphitesql database (with an index and an overflowing blob,
/// so the corruption space touches index pages and overflow chains) and return
/// its raw bytes.
fn build_base() -> Vec<u8> {
    let uniq = SEQ.fetch_add(1, Ordering::Relaxed);
    let path = fuzz_dir().join(format!("base-{uniq}.db"));
    let p = path.to_string_lossy().into_owned();
    rm_db(&p);
    {
        let mut c = Connection::create(&p).unwrap();
        c.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, k INT, v TEXT)")
            .unwrap();
        c.execute("CREATE INDEX ik ON t(k)").unwrap();
        for i in 0..50 {
            c.execute(&format!(
                "INSERT INTO t(k,v) VALUES ({}, 'val{}')",
                i % 7,
                i
            ))
            .unwrap();
        }
        c.execute("CREATE TABLE big(b BLOB)").unwrap();
        let big = "x".repeat(20000);
        c.execute(&format!("INSERT INTO big VALUES ('{big}')"))
            .unwrap();
    }
    let data = std::fs::read(&p).unwrap();
    rm_db(&p);
    data
}

/// Write `bytes` to a fresh file, then open it and run several queries inside
/// `catch_unwind`. Returns `true` if the database opened: `Connection::open`
/// succeeded and the first statement read the header and schema (the open is
/// deferred to it, as in SQLite). The other queries' results are
/// intentionally ignored — we only care that nothing panicked. Panics
/// (failing the test) if any reader path unwinds.
fn open_no_panic(bytes: &[u8], tag: &str) -> bool {
    let uniq = SEQ.fetch_add(1, Ordering::Relaxed);
    let path = fuzz_dir().join(format!("{uniq}-{}.db", tag.replace(['/', ' '], "_")));
    let p = path.to_string_lossy().into_owned();
    rm_db(&p);
    {
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(bytes).unwrap();
    }
    let pc = p.clone();
    let r = catch_unwind(AssertUnwindSafe(move || -> bool {
        match Connection::open(&pc) {
            Ok(c) => {
                let opened = c.query("SELECT 1").is_ok();
                let _ = c.query("SELECT * FROM t");
                let _ = c.query("SELECT * FROM t WHERE k = 3");
                let _ = c.query("SELECT * FROM t WHERE id = 10");
                let _ = c.query("SELECT * FROM big");
                let _ = c.query("SELECT count(*) FROM t");
                let _ = c.query("SELECT name FROM sqlite_schema");
                let _ = c.query("PRAGMA integrity_check");
                opened
            }
            Err(_) => false,
        }
    }));
    rm_db(&p);
    match r {
        Ok(opened) => opened,
        Err(_) => panic!("reader PANICKED on corrupted input (tag={tag})"),
    }
}

fn page_size_of(base: &[u8]) -> usize {
    let raw = u16::from_be_bytes([base[16], base[17]]) as usize;
    if raw <= 1 { 65536 } else { raw }
}

#[test]
fn truncation_at_many_lengths() {
    let base = build_base();
    // Every length from 0 up to a few pages in: 0 bytes, 50, 99, 100, half a
    // page, page boundaries ± 1, etc. are all covered by the dense sweep.
    let cap = base.len().min(9000);
    for len in 0..cap {
        let opened = open_no_panic(&base[..len], &format!("trunc-{len}"));
        // Anything shorter than the 100-byte header cannot be a database —
        // except an empty file, which sqlite3 (and graphitesql) open as a
        // fresh, empty database.
        if (1..100).contains(&len) {
            assert!(!opened, "a {len}-byte file must not open as a database");
        }
    }
}

#[test]
fn corrupted_header_fields() {
    let base = build_base();
    // Single-byte mutations across the whole 100-byte header.
    for pos in 0..100usize {
        for val in [0u8, 1, 7, 0x55, 0x80, 0xff] {
            let mut b = base.clone();
            b[pos] = val;
            open_no_panic(&b, &format!("hdr-{pos}-{val}"));
        }
    }
    // Page size: 0, 1, 7, 3, 100, non-power-of-two, 0xFFFF, etc. All but the
    // sentinel/valid ones are structurally impossible and must error.
    for ps in [0u16, 1, 3, 7, 100, 0x1ff, 0x201, 3000, 4097, 0xffff] {
        let mut b = base.clone();
        b[16..18].copy_from_slice(&ps.to_be_bytes());
        let opened = open_no_panic(&b, &format!("ps-{ps}"));
        let valid = ps == 1 || (ps >= 512 && ps.is_power_of_two());
        if !valid {
            assert!(!opened, "page size {ps} must be rejected");
        }
    }
    // Reserved-space byte (offset 20): the full range, including absurd values.
    for r in 0u8..=255 {
        let mut b = base.clone();
        b[20] = r;
        open_no_panic(&b, &format!("resv-{r}"));
    }
    // Out-of-range text-encoding word (offset 56..60). prepare.c
    // `sqlite3InitOne` uses `meta & 3`, with 0 meaning UTF-8: 0 and 4 open
    // as UTF-8 (like sqlite3 3.55); 0xff / 0xffff_ffff select UTF-16BE, whose
    // schema then reads as malformed -- they only need to not panic.
    for enc in [0u32, 4, 0xff, 0xffff_ffff] {
        let mut b = base.clone();
        b[56..60].copy_from_slice(&enc.to_be_bytes());
        let opened = open_no_panic(&b, &format!("enc-{enc}"));
        if enc & 3 == 0 {
            assert!(opened, "text encoding {enc} must open as UTF-8 like SQLite");
        }
    }
    // 32-bit header pointers/counts wildly wrong: in-header page count, freelist
    // trunk, freelist count, largest-root-page (auto-vacuum).
    for off in [28u32, 32, 36, 52] {
        for val in [1u32, 2, 0x7fff_ffff, 0xffff_ffff] {
            let mut b = base.clone();
            b[off as usize..off as usize + 4].copy_from_slice(&val.to_be_bytes());
            open_no_panic(&b, &format!("h32-{off}-{val}"));
        }
    }
    // Bad magic: never opens.
    let mut bad_magic = base.clone();
    bad_magic[0] = b'X';
    assert!(!open_no_panic(&bad_magic, "bad-magic"));
}

#[test]
fn corrupted_btree_pages() {
    let base = build_base();
    let ps = page_size_of(&base);
    // Dense single-byte corruption across the b-tree pages (page 1 body and the
    // following pages): exercises page-type bytes, cell counts, the cell-pointer
    // array, and cell contents.
    let end = base.len().min(ps * 3);
    for pos in 100..end {
        for val in [0u8, 0xff, 0x02, 0x05, 0x0a, 0x0d] {
            let mut b = base.clone();
            b[pos] = val;
            open_no_panic(&b, &format!("pg-{pos}-{val}"));
        }
    }

    // Targeted structural attacks on each page's header & cell-pointer array:
    // bogus page-type byte, absurd cell counts, and cell pointers that point
    // past the page / to byte 0 / overlap.
    let npages = (base.len() / ps).min(4);
    for pg in 0..npages {
        let pstart = pg * ps;
        let body = if pg == 0 { 100 } else { 0 };

        // Page-type byte -> every value (most are invalid).
        for ty in 0u8..=255 {
            let mut b = base.clone();
            b[pstart + body] = ty;
            open_no_panic(&b, &format!("ptype-{pg}-{ty}"));
        }

        // Cell count -> huge / off-by-one.
        for nc in [0xffffu16, 0x7fff, 0x00ff, 1] {
            let mut b = base.clone();
            b[pstart + body + 3..pstart + body + 5].copy_from_slice(&nc.to_be_bytes());
            open_no_panic(&b, &format!("ncells-{pg}-{nc}"));
        }

        // Cell-pointer array entries -> offsets past the page, into the header,
        // to zero, overlapping. Hit the first 24 slots.
        for k in 0..24usize {
            for off in [
                0xffffu16,
                0x0000,
                (ps as u16).wrapping_sub(1),
                1,
                8,
                body as u16,
            ] {
                let mut b = base.clone();
                let at = pstart + body + 8 + 2 * k;
                if at + 2 <= b.len() {
                    b[at..at + 2].copy_from_slice(&off.to_be_bytes());
                    open_no_panic(&b, &format!("cellptr-{pg}-{k}-{off}"));
                }
            }
        }
    }
}

#[test]
fn whole_page_and_random_garbage() {
    let base = build_base();
    let ps = page_size_of(&base);
    let npages = base.len() / ps;

    // Fill each page with a fixed pattern (page 1 keeps its header).
    for pg in 0..npages {
        for pat in [0u8, 0xff, 0xaa, 0x55] {
            let mut b = base.clone();
            let start = if pg == 0 { 100 } else { pg * ps };
            let end = (pg + 1) * ps;
            for byte in &mut b[start..end] {
                *byte = pat;
            }
            open_no_panic(&b, &format!("fill-{pg}-{pat}"));
        }
    }

    // Whole-file pseudo-random garbage (a simple deterministic LCG) of many
    // lengths, half of them keeping a valid magic so parsing proceeds further.
    let mut state: u64 = 0x1234_5678_9abc_def0;
    for trial in 0..300 {
        let len = (state as usize % base.len()).max(100);
        let mut b = vec![0u8; len];
        for byte in &mut b {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            *byte = (state >> 33) as u8;
        }
        if trial % 2 == 0 {
            b[0..16].copy_from_slice(b"SQLite format 3\0");
        }
        open_no_panic(&b, &format!("rand-{trial}"));
    }
}

/// Forge a minimal valid header for a 1-page database of arbitrary page size and
/// reserved space, with an empty table-leaf root on page 1. Lets us reach reader
/// code paths (e.g. the payload-overflow split) with a *small* usable size that
/// a real, 4 KiB-page database never produces.
fn forge_header(page_size: u32, reserved: u8) -> Vec<u8> {
    let mut page = vec![0u8; page_size as usize];
    page[0..16].copy_from_slice(b"SQLite format 3\0");
    let raw_ps: u16 = if page_size == 65536 {
        1
    } else {
        page_size as u16
    };
    page[16..18].copy_from_slice(&raw_ps.to_be_bytes());
    page[18] = 1;
    page[19] = 1;
    page[20] = reserved;
    page[21] = 64;
    page[22] = 32;
    page[23] = 32;
    page[28..32].copy_from_slice(&1u32.to_be_bytes()); // size in pages
    page[44..48].copy_from_slice(&4u32.to_be_bytes()); // schema format
    page[56..60].copy_from_slice(&1u32.to_be_bytes()); // utf-8
    page[92..96].copy_from_slice(&1u32.to_be_bytes()); // version-valid-for
    page[100] = 0x0d; // table-leaf root, 0 cells
    page
}

#[test]
fn forged_small_pages_and_overflow() {
    for &ps in &[512u32, 1024, 2048, 65536] {
        for &reserved in &[0u8, 1, 100, 200, 250, 255] {
            if reserved as u32 >= ps {
                continue;
            }
            let mut b = forge_header(ps, reserved);
            open_no_panic(&b, &format!("forge-{ps}-{reserved}"));

            // Bogus 9-byte varint payload lengths planted in the body, to drive
            // the payload-split / overflow math with attacker-controlled sizes.
            for at in [100usize, 108, 110, 116] {
                let mut bb = b.clone();
                if at + 9 <= bb.len() {
                    for byte in &mut bb[at..at + 8] {
                        *byte = 0xff;
                    }
                    bb[at + 8] = 0x7f;
                    open_no_panic(&bb, &format!("varint-{ps}-{reserved}-{at}"));
                }
            }

            // Claim one cell whose payload overflows onto a page past EOF.
            b[103..105].copy_from_slice(&1u16.to_be_bytes()); // num_cells = 1
            b[108..110].copy_from_slice(&111u16.to_be_bytes()); // cell ptr -> 111
            if 111 + 12 <= b.len() {
                b[111] = 0x81; // payload-length varint, continuation
                b[112] = 0x00; // -> 128 bytes
                b[113] = 0x01; // rowid varint = 1
                b[114..118].copy_from_slice(&0xffff_ffffu32.to_be_bytes()); // overflow page
                open_no_panic(&b, &format!("overflow-{ps}-{reserved}"));
            }
        }
    }
}

#[test]
fn corrupted_wal_sidecar() {
    let base = build_base();
    let ps = page_size_of(&base);
    let path = fuzz_dir().join(format!(
        "wal-{}-{}.db",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let p = path.to_string_lossy().into_owned();
    let wp = format!("{p}-wal");
    rm_db(&p);
    let _ = std::fs::remove_file(&wp);
    std::fs::write(&p, &base).unwrap();

    let mut state: u64 = 0xdead_beef_cafe_babe;
    for trial in 0..200 {
        let len = 32 + (state as usize % (4 * (ps + 24)));
        let mut w = vec![0u8; len];
        for byte in &mut w {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            *byte = (state >> 40) as u8;
        }
        if trial % 3 == 0 {
            // Plausible WAL magic + page size so frame parsing proceeds.
            w[0..4].copy_from_slice(&0x377f_0682u32.to_be_bytes());
            w[8..12].copy_from_slice(&(ps as u32).to_be_bytes());
        }
        std::fs::write(&wp, &w).unwrap();
        let r = catch_unwind(AssertUnwindSafe(|| {
            if let Ok(c) = Connection::open(&p) {
                let _ = c.query("SELECT * FROM t");
                let _ = c.query("PRAGMA integrity_check");
            }
        }));
        if r.is_err() {
            rm_db(&p);
            let _ = std::fs::remove_file(&wp);
            panic!("WAL reader PANICKED on corrupted sidecar (trial={trial})");
        }
    }
    rm_db(&p);
    let _ = std::fs::remove_file(&wp);
}

// ---------------------------------------------------------------------------
// Seeded random-mutation campaign.
//
// Each trial picks one of several base databases (rowid + index + overflow,
// WITHOUT ROWID with a deep tree and a freelist, auto-vacuum with pointer-map
// pages, 512-byte pages), applies a handful of random structural mutations
// (byte / bit / 16- and 32-bit "interesting" values / page copies / zeroed
// ranges / truncation), then reads AND writes the result inside
// `catch_unwind`. A panic or a hang is a finding; the mutation list is then
// minimized (delta debugging, keeping the same panic location) and reported.
//
// Knobs (all optional):
// - `GSQL_FUZZ_SEED`    — first seed (default 1)
// - `GSQL_FUZZ_ITERS`   — number of trials (default 300; unbounded when only
//                         `GSQL_FUZZ_SECS` is set)
// - `GSQL_FUZZ_THREADS` — worker threads (default 4)
// - `GSQL_FUZZ_OUT`     — directory to write minimized corrupt databases to;
//                         when set, findings are recorded instead of failing
// - `GSQL_FUZZ_TRACE`   — print each trial's seed before running it (to name
//                         the trial behind an uncatchable abort)
// - `GSQL_FUZZ_DUMP`    — with `GSQL_FUZZ_OUT`, also write every trial's
//                         database there before running it
// - `GSQL_FUZZ_HANG_SECS` — a trial running longer is a hang (default 60)
// - `GSQL_FUZZ_SECS`   — stop after this many seconds (default: no limit)
// - `GSQL_FUZZ_COV`    — also measure (and print) coverage in the plain
//                        random campaign, for comparison
//
// `coverage_guided_corruption_campaign` runs the same trials guided by
// coverage (see `campaign`); it defaults to 100 trials on one thread.
// ---------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// Build a base database from `sql` (run through graphitesql) and return
/// its bytes.
fn build_from(sql: &str) -> Vec<u8> {
    let uniq = SEQ.fetch_add(1, Ordering::Relaxed);
    let path = fuzz_dir().join(format!("cbase-{uniq}.db"));
    let p = path.to_string_lossy().into_owned();
    rm_db(&p);
    {
        let mut c = Connection::create(&p).unwrap();
        c.execute_batch(sql).unwrap();
    }
    let data = std::fs::read(&p).unwrap();
    rm_db(&p);
    data
}

fn campaign_bases() -> Vec<Vec<u8>> {
    // Deterministic pseudo-random blobs, so every base (and so every seed)
    // is reproducible.
    let mut rows = String::new();
    let mut r = Rng::new(0xb10b);
    for i in 0..400 {
        let hex: String = (0..(i * 37) % 300)
            .map(|_| format!("{:02x}", r.next() as u8))
            .collect();
        rows += &format!(
            "INSERT INTO w VALUES ('k{i:04}', {}, x'{hex}', 'v{}');",
            i % 13,
            i
        );
    }
    let mut small = String::new();
    for i in 0..300 {
        small += &format!(
            "INSERT INTO s VALUES ({i}, 'text value number {i}', {});",
            i * 3
        );
    }
    vec![
        build_base(),
        build_from(&format!(
            "CREATE TABLE w(k TEXT PRIMARY KEY, g INT, b BLOB, v TEXT) WITHOUT ROWID;
             CREATE INDEX wg ON w(g, v);
             BEGIN; {rows} COMMIT;
             DELETE FROM w WHERE g IN (3, 7);"
        )),
        build_from(&format!(
            "PRAGMA auto_vacuum = FULL;
             CREATE TABLE w(k TEXT PRIMARY KEY, g INT, b BLOB, v TEXT);
             CREATE INDEX wg ON w(g);
             BEGIN; {rows} COMMIT;
             DELETE FROM w WHERE g < 5;"
        )),
        build_from(&format!(
            "PRAGMA page_size = 512;
             CREATE TABLE s(id INTEGER PRIMARY KEY, t TEXT, n INT);
             CREATE INDEX st ON s(t);
             CREATE UNIQUE INDEX sn ON s(n DESC);
             CREATE VIEW sv AS SELECT * FROM s WHERE n > 10;
             CREATE TRIGGER str AFTER INSERT ON s BEGIN UPDATE s SET n = n + 1 WHERE id = new.id; END;
             BEGIN; {small} COMMIT;
             DELETE FROM s WHERE id % 4 = 0;"
        )),
        // WAL mode with incremental auto-vacuum: the workload's writes go
        // through WAL frames, checkpoints and the incremental vacuum.
        build_from(&format!(
            "PRAGMA auto_vacuum = INCREMENTAL;
             PRAGMA journal_mode = WAL;
             CREATE TABLE t(id INTEGER PRIMARY KEY, k INT, v TEXT);
             CREATE INDEX ik ON t(k);
             CREATE TABLE big(b BLOB);
             CREATE TABLE w(k TEXT PRIMARY KEY, g INT, b BLOB, v TEXT);
             BEGIN; {rows} COMMIT;
             INSERT INTO t(k, v) SELECT value % 7, 'val' || value FROM generate_series(1, 300);
             INSERT INTO big VALUES (zeroblob(30000)), (replace(hex(zeroblob(4500)), '0', 'ab'));
             DELETE FROM w WHERE g % 3 = 1;
             DELETE FROM t WHERE id % 5 = 0;"
        )),
    ]
}

/// One structural mutation, replayable for minimization.
#[derive(Clone, Debug)]
enum Mutation {
    Byte(usize, u8),
    Bit(usize, u8),
    U16(usize, u16),
    U32(usize, u32),
    CopyPage(usize, usize),
    Zero(usize, usize),
    Truncate(usize),
}

fn gen_mutations(rng: &mut Rng, len: usize, ps: usize) -> Vec<Mutation> {
    let npages = (len / ps).max(1);
    let n = 1 + rng.below(6);
    let mut out = Vec::new();
    for _ in 0..n {
        // Bias offsets toward the structurally dense parts: page headers and
        // cell-pointer arrays, and the file header.
        let pg = rng.below(npages);
        let base = pg * ps + if pg == 0 { 100 } else { 0 };
        let off = match rng.below(4) {
            0 => base + rng.below(12),
            1 => base + 8 + rng.below(64),
            2 => rng.below(100),
            _ => rng.below(len),
        }
        .min(len.saturating_sub(1));
        let m = match rng.below(10) {
            0..=2 => Mutation::Byte(off, rng.next() as u8),
            3 | 4 => Mutation::Bit(off, 1 << rng.below(8)),
            5 => Mutation::U16(
                off,
                *[
                    0u16,
                    1,
                    0xffff,
                    0x7fff,
                    0x8000,
                    ps as u16,
                    (ps as u16).wrapping_sub(1),
                    8,
                ]
                .get(rng.below(8))
                .unwrap(),
            ),
            6 => Mutation::U32(
                off,
                *[
                    0u32,
                    1,
                    2,
                    3,
                    npages as u32,
                    npages as u32 + 1,
                    0x7fff_ffff,
                    0xffff_ffff,
                ]
                .get(rng.below(8))
                .unwrap(),
            ),
            7 => Mutation::CopyPage(rng.below(npages), rng.below(npages)),
            8 => Mutation::Zero(off, 1 + rng.below(64)),
            _ => Mutation::Truncate(ps * (1 + rng.below(npages))),
        };
        out.push(m);
    }
    out
}

fn apply(base: &[u8], ms: &[Mutation], ps: usize) -> Vec<u8> {
    let mut b = base.to_vec();
    for m in ms {
        let len = b.len();
        match *m {
            Mutation::Byte(o, v) if o < len => b[o] = v,
            Mutation::Bit(o, v) if o < len => b[o] ^= v,
            Mutation::U16(o, v) if o + 2 <= len => b[o..o + 2].copy_from_slice(&v.to_be_bytes()),
            Mutation::U32(o, v) if o + 4 <= len => b[o..o + 4].copy_from_slice(&v.to_be_bytes()),
            Mutation::CopyPage(s, d) if (s.max(d) + 1) * ps <= len && s != d => {
                // Keep the file header when overwriting page 1.
                let skip = if d == 0 { 100 } else { 0 };
                let src: Vec<u8> = b[s * ps + skip..(s + 1) * ps].to_vec();
                b[d * ps + skip..(d + 1) * ps].copy_from_slice(&src);
            }
            Mutation::Zero(o, n) => {
                let end = (o + n).min(len);
                for x in &mut b[o.min(end)..end] {
                    *x = 0;
                }
            }
            Mutation::Truncate(n) if n < len => b.truncate(n),
            _ => {}
        }
    }
    b
}

thread_local! {
    static LAST_PANIC: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// With `GSQL_FUZZ_TRACE=2`, name each workload statement before running it.
fn trace_stmt(q: &str) {
    if std::env::var("GSQL_FUZZ_TRACE").as_deref() == Ok("2") {
        eprintln!("  STMT {q}");
    }
}

/// The read + write workload; `Err(location)` when it panicked.
fn workload(bytes: &[u8], path: &str) -> Result<(), String> {
    workload_ex(bytes, path, &mut Vec::new())
}

/// A statement's outcome as features for the guided campaign: which
/// statement, and each line of its error message or integrity_check
/// report, cut to its first 40 characters with the digits dropped — the
/// kind of problem, not its page numbers, offsets or values.
fn outcome(feats: &mut Vec<u64>, i: usize, what: &str) {
    use std::hash::{Hash, Hasher};
    for line in what.lines() {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        i.hash(&mut h);
        line.chars()
            .filter(|c| !c.is_ascii_digit())
            .take(40)
            .for_each(|c| c.hash(&mut h));
        feats.push(h.finish());
    }
}

/// The text of a result row, for [`outcome`].
fn row_text(row: &[graphitesql::Value]) -> String {
    row.iter()
        .map(|v| match v {
            graphitesql::Value::Text(t) => t.to_string(),
            v => format!("{v:?}"),
        })
        .collect::<Vec<_>>()
        .join("|")
}

/// [`workload`], recording each statement's outcome in `feats`.
fn workload_ex(bytes: &[u8], path: &str, feats: &mut Vec<u64>) -> Result<(), String> {
    rm_db(path);
    std::fs::write(path, bytes).unwrap();
    let p = path.to_string();
    let r = catch_unwind(AssertUnwindSafe(move || {
        let Ok(mut c) = Connection::open(&p) else {
            outcome(feats, 0, "open failed");
            return;
        };
        let mut n = 0;
        for q in [
            "SELECT 1",
            "SELECT name, type, tbl_name FROM sqlite_schema",
            "SELECT * FROM t",
            "SELECT * FROM t WHERE k = 3",
            "SELECT * FROM t WHERE id = 10",
            "SELECT count(*), sum(length(b)) FROM big",
            "SELECT * FROM w ORDER BY g, v",
            "SELECT * FROM w WHERE k = 'k0042'",
            "SELECT g, count(*) FROM w GROUP BY g",
            "SELECT * FROM w WHERE k > 'k0200' ORDER BY k DESC LIMIT 20",
            "SELECT * FROM s WHERE t > 'text value number 5' ORDER BY t",
            "SELECT * FROM sv WHERE n < 100",
            "SELECT * FROM s WHERE n = 33",
            "PRAGMA integrity_check",
            "PRAGMA quick_check",
            "PRAGMA freelist_count",
            "PRAGMA page_count",
        ] {
            trace_stmt(q);
            n += 1;
            match c.query(q) {
                Ok(r) if q.contains("_check") => {
                    for row in r.rows.iter().take(16) {
                        outcome(feats, n, &row_text(row));
                    }
                }
                Ok(r) => outcome(feats, n, if r.rows.is_empty() { "empty" } else { "rows" }),
                Err(e) => outcome(feats, n, &e.to_string()),
            }
        }
        for q in [
            "INSERT INTO t(k, v) VALUES (99, 'new')",
            "UPDATE t SET v = v || 'x' WHERE k = 2",
            "DELETE FROM t WHERE id % 3 = 0",
            "INSERT INTO w VALUES ('zz', 1, zeroblob(3000), 'q')",
            "UPDATE w SET b = zeroblob(500) WHERE g = 2",
            "DELETE FROM w WHERE g = 4",
            "INSERT INTO s(t, n) VALUES ('another', 100000)",
            "DELETE FROM s WHERE id < 50",
            "CREATE INDEX IF NOT EXISTS newidx ON t(v)",
            "DROP INDEX IF EXISTS wg",
            "UPDATE w NOT INDEXED SET b = zeroblob(600) WHERE g = 2",
            "UPDATE big SET b = b || x'00'",
            "SAVEPOINT sp",
            "DELETE FROM w WHERE g < 6",
            "INSERT INTO t(k, v) SELECT k + 1, v || v FROM t",
            "ROLLBACK TO sp",
            "RELEASE sp",
            "DELETE FROM big",
            "PRAGMA incremental_vacuum(5)",
            "PRAGMA wal_checkpoint(TRUNCATE)",
            "PRAGMA integrity_check",
            "VACUUM",
            "PRAGMA integrity_check",
        ] {
            trace_stmt(q);
            n += 1;
            if q.contains("_check") {
                match c.query(q) {
                    Ok(r) => {
                        for row in r.rows.iter().take(16) {
                            outcome(feats, n, &row_text(row));
                        }
                    }
                    Err(e) => outcome(feats, n, &e.to_string()),
                }
                continue;
            }
            match c.execute(q) {
                Ok(_) => outcome(feats, n, "ok"),
                Err(e) => outcome(feats, n, &e.to_string()),
            }
        }
    }));
    rm_db(path);
    r.map_err(|_| LAST_PANIC.with(|l| l.borrow().clone()))
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// AFL's hit-count buckets (see `tests/fuzz_sql.rs`).
fn bucket(n: u8) -> u8 {
    match n {
        0 => 0,
        1 => 1,
        2 => 2,
        3 => 4,
        4..=7 => 8,
        8..=15 => 16,
        16..=31 => 32,
        32..=127 => 64,
        _ => 128,
    }
}

/// Everything the trials reached: the engine's coverage counters (with
/// the `fuzzcov` feature) and the statements' outcomes.
#[derive(Default)]
struct Seen {
    virgin: Vec<u8>,
    outcomes: std::collections::HashSet<u64>,
}

impl Seen {
    /// Merge one trial; true when it reached anything new.
    fn merge(&mut self, map: &[u8], feats: &[u64]) -> bool {
        if self.virgin.len() < map.len() {
            self.virgin.resize(map.len(), 0);
        }
        let mut new = false;
        for (v, &m) in self.virgin.iter_mut().zip(map) {
            let b = bucket(m);
            if b & !*v != 0 {
                *v |= b;
                new = true;
            }
        }
        for f in feats {
            new |= self.outcomes.insert(*f);
        }
        new
    }
}

#[cfg(feature = "fuzzcov")]
fn cov_reset() {
    graphitesql::fuzzcov::enable(true);
    graphitesql::fuzzcov::reset();
}

#[cfg(feature = "fuzzcov")]
fn cov_snapshot() -> Vec<u8> {
    graphitesql::fuzzcov::snapshot()
}

#[cfg(not(feature = "fuzzcov"))]
fn cov_reset() {}

#[cfg(not(feature = "fuzzcov"))]
fn cov_snapshot() -> Vec<u8> {
    Vec::new()
}

/// A mutant of a corpus entry's mutation list: new mutations added, one
/// dropped, one re-valued, or another entry's (same base) spliced in.
fn mutate_list(
    rng: &mut Rng,
    ms: &[Mutation],
    len: usize,
    ps: usize,
    donors: &[&Vec<Mutation>],
) -> Vec<Mutation> {
    let mut out = ms.to_vec();
    for _ in 0..1 + rng.below(3) {
        match rng.below(5) {
            0 | 1 => {
                let extra = gen_mutations(rng, len, ps);
                let k = 1 + rng.below(extra.len().min(2));
                let at = rng.below(out.len() + 1);
                for (j, m) in extra.into_iter().take(k).enumerate() {
                    out.insert(at + j, m);
                }
            }
            2 if out.len() > 1 => {
                out.remove(rng.below(out.len()));
            }
            3 if !out.is_empty() => {
                let i = rng.below(out.len());
                out[i] = match out[i].clone() {
                    Mutation::Byte(o, _) => Mutation::Byte(o, rng.next() as u8),
                    Mutation::Bit(o, _) => Mutation::Bit(o, 1 << rng.below(8)),
                    Mutation::U16(o, v) => Mutation::U16(o, v ^ (1 << rng.below(16))),
                    Mutation::U32(o, v) => {
                        Mutation::U32(o, v.wrapping_add(rng.below(5) as u32).wrapping_sub(2))
                    }
                    Mutation::Zero(o, n) => Mutation::Zero(o, 1 + rng.below(n * 2)),
                    Mutation::CopyPage(a, _) => Mutation::CopyPage(a, rng.below((len / ps).max(1))),
                    Mutation::Truncate(n) => Mutation::Truncate(n.saturating_sub(ps)),
                };
            }
            _ if !donors.is_empty() => {
                let d = donors[rng.below(donors.len())];
                if !d.is_empty() {
                    let m = d[rng.below(d.len())].clone();
                    let at = rng.below(out.len() + 1);
                    out.insert(at, m);
                }
            }
            _ => {}
        }
    }
    out.truncate(12);
    out
}

#[test]
fn random_mutation_campaign() {
    campaign(false, 300, 4);
}

/// The campaign guided by coverage: a trial whose run reaches a new
/// coverage counter (`fuzzcov` feature) or a new statement outcome (an
/// error message, an integrity_check report line) joins the corpus, and
/// later trials mutate corpus entries. Single-threaded by default, so a
/// default run is deterministic for a given build.
#[test]
fn coverage_guided_corruption_campaign() {
    campaign(true, 100, 1);
}

/// The seeded mutation campaign; see the knobs above, plus
/// `GSQL_FUZZ_SECS` (stop after this many seconds).
fn campaign(guided: bool, default_iters: u64, default_threads: u64) {
    // One campaign at a time: they share the scratch directory and the
    // panic hook.
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let first = env_u64("GSQL_FUZZ_SEED", 1);
    let secs = env_u64("GSQL_FUZZ_SECS", 0);
    // With a time limit and no explicit trial count, the time limit alone
    // bounds the run.
    let iters = if secs > 0 && std::env::var("GSQL_FUZZ_ITERS").is_err() {
        u64::MAX - first
    } else {
        env_u64("GSQL_FUZZ_ITERS", default_iters)
    };
    let threads = env_u64("GSQL_FUZZ_THREADS", default_threads).max(1);
    let measure = guided || std::env::var("GSQL_FUZZ_COV").is_ok();
    let out_dir = std::env::var("GSQL_FUZZ_OUT").ok();
    let trace = std::env::var("GSQL_FUZZ_TRACE").is_ok();
    let dump = std::env::var("GSQL_FUZZ_DUMP").is_ok();
    let t0 = std::time::Instant::now();
    // Record each panic's location (thread-locally) instead of printing it.
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(|info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_default();
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_default();
        LAST_PANIC.with(|l| *l.borrow_mut() = format!("{loc}: {msg}"));
    }));
    let bases = std::sync::Arc::new(campaign_bases());
    let next = std::sync::Arc::new(AtomicU64::new(first));
    let findings = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Seen::default()));
    type Corpus = Vec<(usize, Vec<Mutation>)>;
    let corpus = std::sync::Arc::new(std::sync::Mutex::new(Corpus::new()));
    let runs = std::sync::Arc::new(AtomicU64::new(0));
    // Watchdog: a trial running longer than this is a hang.
    let limit = std::time::Duration::from_secs(env_u64("GSQL_FUZZ_HANG_SECS", 60));
    type Slot = std::sync::Mutex<Option<(u64, std::time::Instant, String)>>;
    let started: std::sync::Arc<Vec<Slot>> =
        std::sync::Arc::new((0..threads).map(|_| std::sync::Mutex::new(None)).collect());
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let started = started.clone();
        let done = done.clone();
        std::thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                for s in started.iter() {
                    if let Some((seed, t, desc)) = &*s.lock().unwrap()
                        && t.elapsed() > limit
                    {
                        eprintln!("HANG: corruption trial seed={seed} exceeded {limit:?}: {desc}");
                        std::process::abort();
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        });
    }
    let mut hs = Vec::new();
    for w in 0..threads as usize {
        let (bases, next, findings, out_dir, started) = (
            bases.clone(),
            next.clone(),
            findings.clone(),
            out_dir.clone(),
            started.clone(),
        );
        let (seen, corpus, runs) = (seen.clone(), corpus.clone(), runs.clone());
        hs.push(std::thread::spawn(move || {
            let path = campaign_dir()
                .join(format!("camp-{w}.db"))
                .to_string_lossy()
                .into_owned();
            loop {
                let seed = next.fetch_add(1, Ordering::Relaxed);
                if seed >= first + iters || (secs > 0 && t0.elapsed().as_secs() >= secs) {
                    break;
                }
                let mut rng = Rng::new(seed);
                // A fresh mutation list, or (guided) a mutant of a corpus
                // entry's.
                let (bi, ms) = {
                    let pool = corpus.lock().unwrap();
                    if !guided || pool.len() < 4 || rng.below(10) == 0 {
                        drop(pool);
                        let bi = rng.below(bases.len());
                        let base = &bases[bi];
                        (bi, gen_mutations(&mut rng, base.len(), page_size_of(base)))
                    } else {
                        let (bi, ms) = &pool[rng.below(pool.len())];
                        let base = &bases[*bi];
                        let donors: Vec<&Vec<Mutation>> =
                            pool.iter().filter(|e| e.0 == *bi).map(|e| &e.1).collect();
                        let ms = mutate_list(&mut rng, ms, base.len(), page_size_of(base), &donors);
                        (*bi, ms)
                    }
                };
                let base = &bases[bi];
                let ps = page_size_of(base);
                if let (Some(d), true) = (&out_dir, dump) {
                    let _ = std::fs::create_dir_all(d);
                    let _ = std::fs::write(format!("{d}/trial-{seed}.db"), apply(base, &ms, ps));
                }
                if trace {
                    // An abort (e.g. a huge allocation) cannot be caught: the
                    // last traced seed of a thread names the culprit.
                    eprintln!("TRIAL seed={seed} base={bi} mutations={ms:?}");
                }
                *started[w].lock().unwrap() = Some((
                    seed,
                    std::time::Instant::now(),
                    format!("base={bi} mutations={ms:?}"),
                ));
                let mut feats = Vec::new();
                cov_reset();
                let r = workload_ex(&apply(base, &ms, ps), &path, &mut feats);
                let map = cov_snapshot();
                runs.fetch_add(1, Ordering::Relaxed);
                if let Err(loc) = r {
                    // Minimize: drop mutations while the same panic persists.
                    let mut cur = ms.clone();
                    let mut i = 0;
                    while i < cur.len() && (secs == 0 || t0.elapsed().as_secs() < secs) {
                        let mut cand = cur.clone();
                        cand.remove(i);
                        if workload(&apply(base, &cand, ps), &path).err().as_deref()
                            == Some(loc.as_str())
                        {
                            cur = cand;
                        } else {
                            i += 1;
                        }
                    }
                    let desc = format!("seed={seed} base={bi} panic={loc} mutations={cur:?}");
                    eprintln!("FINDING {desc}");
                    if let Some(d) = &out_dir {
                        let _ = std::fs::create_dir_all(d);
                        let _ =
                            std::fs::write(format!("{d}/corrupt-{seed}.db"), apply(base, &cur, ps));
                        let _ = std::fs::write(format!("{d}/corrupt-{seed}.txt"), &desc);
                    }
                    findings.lock().unwrap().push(desc);
                } else if measure && seen.lock().unwrap().merge(&map, &feats) && guided {
                    corpus.lock().unwrap().push((bi, ms));
                }
                *started[w].lock().unwrap() = None;
            }
        }));
    }
    for h in hs {
        h.join().unwrap();
    }
    done.store(true, Ordering::Relaxed);
    std::panic::set_hook(prev);
    // Only the campaign's own directory: other tests of this binary run
    // concurrently in `fuzz_dir()`.
    let _ = std::fs::remove_dir_all(campaign_dir());
    if measure {
        let s = seen.lock().unwrap();
        eprintln!(
            "fuzz_corruption {}: {} trials, {} counters hit, {} outcomes, corpus {}, {:.0?}",
            if guided { "guided" } else { "random" },
            runs.load(Ordering::Relaxed),
            s.virgin.iter().filter(|&&v| v != 0).count(),
            s.outcomes.len(),
            corpus.lock().unwrap().len(),
            t0.elapsed()
        );
    }
    let f = findings.lock().unwrap();
    if out_dir.is_none() {
        assert!(
            f.is_empty(),
            "{} corruption finding(s):\n{}",
            f.len(),
            f.join("\n")
        );
    }
}

/// Minimized findings of the campaign above, replayed as regressions: each
/// used to panic, abort or hang and must now just return errors.
#[test]
fn campaign_regressions() {
    use Mutation::*;
    let bases = campaign_bases();
    let cases: Vec<(&str, usize, Vec<Mutation>)> = vec![
        // auto-vacuum switched on in a database without pointer-map pages:
        // the commit's ptrmap rebuild underflowed on a ptrmap page number.
        ("ptrmap-underflow", 0, vec![Bit(54, 16)]),
        // a child-pointer cycle: VACUUM's index cursor descended forever.
        (
            "cursor-cycle",
            1,
            vec![
                Byte(70984, 88),
                Byte(29667, 93),
                CopyPage(1, 8),
                U32(25, 22),
            ],
        ),
        // a bogus payload size: a multi-terabyte allocation abort.
        ("payload-size", 1, vec![Zero(40991, 14), CopyPage(3, 8)]),
        // a freelist count of 0xffffffff: freeing a page overflowed it.
        (
            "freelist-count-wrap",
            2,
            vec![U32(36, 4294967295), Byte(32776, 106)],
        ),
        // a page shared by two trees: the ptrmap rebuild walked forever.
        (
            "ptrmap-walk-cycle",
            2,
            vec![
                CopyPage(2, 18),
                Bit(82, 4),
                Byte(65541, 120),
                CopyPage(4, 11),
                Bit(85, 128),
                Byte(86058, 182),
            ],
        ),
        // a leaf page copied over another (the copy reached again past the
        // original): the one-pass UPDATE's OP_IdxInsert sought its key,
        // landing on the original, and the scan went round forever, where
        // SQLite writes at the cursor (BTREE_SAVEPOSITION).
        ("update-copied-page", 1, vec![CopyPage(4, 21)]),
        // A freelist trunk (or its successor) that is also a b-tree page:
        // allocating while that page is being edited read its taken
        // (empty) buffer.
        (
            "wal-freelist-trunk",
            4,
            vec![Byte(61440, 193), Bit(110603, 1)],
        ),
        ("freelist-trunk-in-tree", 0, vec![Bit(35, 4)]),
    ];
    let path = fuzz_dir().join("regress.db").to_string_lossy().into_owned();
    // With `GSQL_FUZZ_OUT`, write each base and case database there.
    let out_dir = std::env::var("GSQL_FUZZ_OUT").ok();
    for (tag, bi, ms) in cases {
        let base = &bases[bi];
        let ps = page_size_of(base);
        if let Some(d) = &out_dir {
            let _ = std::fs::create_dir_all(d);
            let _ = std::fs::write(format!("{d}/base-{bi}.db"), base);
            let _ = std::fs::write(format!("{d}/regress-{tag}.db"), apply(base, &ms, ps));
        }
        if let Err(loc) = workload(&apply(base, &ms, ps), &path) {
            panic!("{tag}: PANICKED at {loc}");
        }
    }
}
