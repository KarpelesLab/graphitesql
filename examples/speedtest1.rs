//! A port of the `main` test set of SQLite's `test/speedtest1.c` benchmark,
//! run through graphitesql's Rust API.
//!
//! Every test issues the same SQL, in the same order, with the same bound
//! parameters as the C program (the pseudo-random generator, `swizzle()`, and
//! the English number names are reproduced exactly), so its wall times can be
//! compared one-to-one with the real `speedtest1 --testset main`. The
//! `--verify` byte count must match SQLite's; the hash matches too except where
//! a query has no `ORDER BY` (test 310's four-way join) and the two engines'
//! join orders emit the same rows in a different order — diff the `--output`
//! files sorted to check. `scripts/speedtest-compare.sh` builds the C program
//! against the SQLite amalgamation and prints both side by side.
//!
//! ```text
//! cargo run --release --example speedtest1 -- [--size N] [--memdb] [--journal M] [--verify] [--output FILE] [--skip N,..] [--only N,..] [DBFILE]
//! ```
//!
//! Like `speedtest1`, each test prepares its statement once
//! (`Connection::prepare_mut`) and re-runs it for every iteration with fresh
//! parameter bindings, reusing its compiled program: a query is stepped row
//! by row like speedtest1's `sqlite3_step` loop, reading each column borrowed
//! (`Statement::query` + `Rows::next`); any other statement runs with
//! `Statement::execute`.
//!
//! `--output FILE` (implies `--verify`) writes the hashed result text to
//! `FILE`, like speedtest1's own `--output`, so the two can be diffed.
//! `--skip 230,270` leaves out individual tests (they print `skipped`); later
//! tests still run against whatever state the earlier ones left behind.
//! `--only 100,400,410` runs just the listed tests (handy for profiling; a
//! test that reads an earlier test's table needs that test listed too).

use std::fmt::Write as _;
use std::io::Write;
use std::time::Instant;

use graphitesql::{Connection, Statement, Value, ValueRef, ValueType};

const NAMEWIDTH: usize = 60;
const DOTS: &str = ".......................................................................";

/// The RC4-style hash speedtest1 uses for `--verify`.
struct Hash {
    i: u8,
    j: u8,
    s: [u8; 256],
    /// `--output FILE`: a copy of every hashed byte, to diff against the C
    /// program's `--output` when the verification hashes disagree.
    out: Option<std::io::BufWriter<std::fs::File>>,
}

impl Hash {
    fn new() -> Hash {
        let mut s = [0u8; 256];
        for (k, b) in s.iter_mut().enumerate() {
            *b = k as u8;
        }
        Hash {
            i: 0,
            j: 0,
            s,
            out: None,
        }
    }

    fn update(&mut self, data: &[u8]) {
        if let Some(out) = &mut self.out {
            let _ = out.write_all(data);
        }
        let (mut i, mut j) = (self.i, self.j);
        for &d in data {
            j = j.wrapping_add(self.s[i as usize]).wrapping_add(d);
            self.s.swap(i as usize, j as usize);
            i = i.wrapping_add(1);
        }
        self.i = i;
        self.j = j;
    }

    fn finish(&mut self) -> [u8; 32] {
        let (mut i, mut j) = (self.i, self.j);
        let mut r = [0u8; 32];
        for out in r.iter_mut() {
            i = i.wrapping_add(1);
            let mut t = self.s[i as usize];
            j = j.wrapping_add(t);
            self.s[i as usize] = self.s[j as usize];
            self.s[j as usize] = t;
            t = t.wrapping_add(self.s[i as usize]);
            *out = self.s[t as usize];
        }
        r
    }
}

/// A statement prepared by `prepare()` and run by `run()`, plus whether it
/// returns rows.
struct Stmt<'c> {
    st: Statement<'c>,
    is_query: bool,
    /// The SQL text, for error messages.
    sql: String,
}

impl Stmt<'_> {
    fn bind(&mut self, idx: usize, v: Value) {
        if let Err(e) = self.st.bind(idx, v) {
            fatal(&format!("{}\nError: {e}", self.st.sql()));
        }
    }

    fn bind_int(&mut self, idx: usize, v: i64) {
        self.bind(idx, Value::Integer(v));
    }

    fn bind_text(&mut self, idx: usize, v: &str) {
        self.bind(idx, Value::Text(v.into()));
    }
}

struct Speedtest {
    db: Connection,
    t: Tester,
}

/// Everything but the connection, so a test can hold a statement (which
/// borrows the connection) while it updates the rest.
struct Tester {
    sz_test: u32,
    verify: bool,
    skip: Vec<u32>,
    only: Vec<u32>,
    x: u32,
    y: u32,
    start: Instant,
    total_ms: u128,
    test_no: u32,
    hash: Hash,
    n_res_byte: u64,
    /// The result text of the last statement run (speedtest1's `zResult`).
    result: Vec<u8>,
    /// Scratch for a number rendered as text.
    buf: String,
}

impl Tester {
    fn random(&mut self) -> u32 {
        self.x = (self.x >> 1) ^ ((1u32.wrapping_add(!(self.x & 1))) & 0xd000_0001);
        self.y = self.y.wrapping_mul(1_103_515_245).wrapping_add(12345);
        self.x ^ self.y
    }

    /// Start test `num`; returns `false` (after printing a `skipped` line) if
    /// it was excluded with `--skip` or not listed in `--only`.
    #[inline(never)]
    fn begin_test(&mut self, num: u32, name: &str) -> bool {
        let name = if name.len() > NAMEWIDTH {
            &name[..NAMEWIDTH]
        } else {
            name
        };
        print!("{num:4} - {name}{} ", &DOTS[..NAMEWIDTH - name.len()]);
        if self.skip.contains(&num) || (!self.only.is_empty() && !self.only.contains(&num)) {
            println!(" skipped");
            return false;
        }
        let _ = std::io::stdout().flush();
        self.test_no = num;
        self.result.clear();
        self.x = 0xad13_1d0b;
        self.y = 0x44f9_eac8;
        self.start = Instant::now();
        true
    }

    fn end_test(&mut self) {
        let ms = self.start.elapsed().as_millis();
        self.total_ms += ms;
        println!("{:4}.{:03}s", ms / 1000, ms % 1000);
        self.test_no = 0;
    }

    fn final_report(&mut self) {
        println!(
            "       TOTAL{} {:4}.{:03}s",
            &DOTS[..NAMEWIDTH - 5],
            self.total_ms / 1000,
            self.total_ms % 1000
        );
        if self.verify {
            self.hash.update(b"\n");
            let r = self.hash.finish();
            print!("Verification Hash: {} ", self.n_res_byte);
            for b in &r[..24] {
                print!("{b:02x}");
            }
            println!();
        }
    }

    /// `sqlite3_exec` equivalent: run a script, discarding any rows.
    fn exec(&mut self, db: &mut Connection, sql: &str) {
        let head = sql.trim_start().get(..6);
        // A result-returning PRAGMA (`integrity_check`) must actually run, as
        // it does under `sqlite3_exec`; `execute_batch` would treat it as a
        // setter and skip the work.
        let r = if head.is_some_and(|p| p.eq_ignore_ascii_case("PRAGMA")) {
            db.query(sql).map(|_| ())
        } else if head.is_some_and(|p| p.eq_ignore_ascii_case("SELECT")) {
            // `sqlite3_exec` with no callback: step every row, reading no
            // column.
            db.prepare_mut(sql).and_then(|mut st| {
                let mut rows = st.query()?;
                while rows.next()?.is_some() {}
                Ok(())
            })
        } else {
            db.execute_batch(sql)
        };
        if let Err(e) = r {
            fatal(&format!("SQL error: {e}\n{sql}"));
        }
    }

    /// `sqlite3_prepare`: compile `sql` once for the whole test.
    fn prepare<'c>(&mut self, db: &'c mut Connection, sql: &str) -> Stmt<'c> {
        let is_query = {
            let t = sql.trim_start().as_bytes();
            t.len() >= 6 && t[..6].eq_ignore_ascii_case(b"SELECT")
        };
        let st = db
            .prepare_mut(sql)
            .unwrap_or_else(|e| fatal(&format!("{sql}\nError: {e}")));
        Stmt {
            st,
            is_query,
            sql: sql.to_string(),
        }
    }

    /// Step the current statement to completion, consuming every result
    /// column as text (as speedtest1 does via `sqlite3_column_text`).
    fn run(&mut self, stmt: &mut Stmt) {
        self.result.clear();
        let Stmt { st, is_query, sql } = stmt;
        if !*is_query {
            if let Err(e) = st.execute() {
                fatal(&format!("{sql}\nError: {e}"));
            }
            return;
        }
        let Tester {
            verify,
            hash,
            n_res_byte,
            result,
            buf,
            ..
        } = self;
        let mut rows = match st.query() {
            Ok(rows) => rows,
            Err(e) => fatal(&format!("{sql}\nError: {e}")),
        };
        loop {
            let row = match rows.next() {
                Ok(Some(row)) => row,
                Ok(None) => break,
                Err(e) => fatal(&format!("{sql}\nError: {e}")),
            };
            for i in 0..row.len() {
                buf.clear();
                // `sqlite3_column_type` + `sqlite3_column_text`: numbers are
                // rendered as text, text and blobs read as their exact bytes.
                let ty = row.column_type(i).unwrap_or(ValueType::Null);
                let (tc, z): (u8, &[u8]) = match ty {
                    ValueType::Null => (b'N', b"nil"),
                    ValueType::Integer | ValueType::Real => {
                        let tc = match row.get_ref(i) {
                            Some(ValueRef::Integer(n)) => {
                                let _ = write!(buf, "{n}");
                                b'I'
                            }
                            Some(ValueRef::Real(f)) => {
                                let _ = write!(buf, "{f}");
                                b'F'
                            }
                            _ => b'N',
                        };
                        (tc, buf.as_bytes())
                    }
                    ValueType::Text => (b'T', row.get_bytes(i).unwrap_or_default()),
                    ValueType::Blob => (b'B', row.get_bytes(i).unwrap_or_default()),
                };
                if *verify {
                    if *n_res_byte != 0 {
                        hash.update(&[b'\n', tc]);
                    } else {
                        hash.update(&[tc]);
                    }
                    match ty {
                        ValueType::Real => *n_res_byte += 2,
                        ValueType::Blob => {
                            const HEX: &[u8; 16] = b"0123456789abcdef";
                            for &c in z {
                                hash.update(&[HEX[(c >> 4) as usize], HEX[(c & 15) as usize]]);
                            }
                            *n_res_byte += z.len() as u64 * 2 + 2;
                        }
                        _ => {
                            hash.update(z);
                            *n_res_byte += z.len() as u64 + 2;
                        }
                    }
                }
                if result.len() + z.len() < 3000 - 2 {
                    if !result.is_empty() {
                        result.push(b' ');
                    }
                    result.extend_from_slice(z);
                }
            }
        }
    }
}

fn fatal(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(1);
}

/// Map `inp` within 1..=limit into another number, chaotically and invertibly.
fn swizzle(mut inp: u32, mut limit: u32) -> u32 {
    let mut out = 0u32;
    while limit != 0 {
        out = (out << 1) | (inp & 1);
        inp >>= 1;
        limit >>= 1;
    }
    out
}

fn roundup_allones(limit: u32) -> u32 {
    let mut m = 1u32;
    while m < limit {
        m = (m << 1) + 1;
    }
    m
}

/// The English name of `n` (`123` -> `"one hundred twenty three"`).
fn numbername(mut n: u32, out: &mut String) {
    const ONES: [&str; 20] = [
        "zero",
        "one",
        "two",
        "three",
        "four",
        "five",
        "six",
        "seven",
        "eight",
        "nine",
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
        "nineteen",
    ];
    const TENS: [&str; 10] = [
        "", "ten", "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
    ];
    let start = out.len();
    let sep = |out: &mut String| {
        if out.len() > start {
            out.push(' ');
        }
    };
    if n >= 1_000_000_000 {
        numbername(n / 1_000_000_000, out);
        out.push_str(" billion");
        n %= 1_000_000_000;
    }
    if n >= 1_000_000 {
        sep(out);
        numbername(n / 1_000_000, out);
        out.push_str(" million");
        n %= 1_000_000;
    }
    if n >= 1000 {
        sep(out);
        numbername(n / 1000, out);
        out.push_str(" thousand");
        n %= 1000;
    }
    if n >= 100 {
        sep(out);
        out.push_str(ONES[(n / 100) as usize]);
        out.push_str(" hundred");
        n %= 100;
    }
    if n >= 20 {
        sep(out);
        out.push_str(TENS[(n / 10) as usize]);
        n %= 10;
    }
    if n > 0 {
        sep(out);
        out.push_str(ONES[n as usize]);
    }
    if out.len() == start {
        out.push_str("zero");
    }
}

/// The English name of `n` in the reused buffer `buf` (speedtest1.c writes
/// it into a fixed buffer, so building it costs no allocation there either).
fn name_of(buf: &mut String, n: u32) -> &str {
    buf.clear();
    numbername(n, buf);
    buf
}

fn est_square_root(x: i32) -> i32 {
    let mut y0 = x / 2;
    let mut n = 0;
    while y0 > 0 && n < 10 {
        let y1 = (y0 + x / y0) / 2;
        if y1 == y0 {
            break;
        }
        y0 = y1;
        n += 1;
    }
    y0
}

/// `testset_main` of speedtest1.c (default options: no NOT NULL, `UNIQUE`
/// instead of `PRIMARY KEY`, rowid tables, no TEMP tables).
fn testset_main(s: &mut Speedtest) {
    let Speedtest { db, t: g } = s;
    let mut sz = g.sz_test * 500;
    let mut n = sz;
    let mut maxb = roundup_allones(sz);
    let mut znum = String::new();

    if g.begin_test(100, &format!("{n} INSERTs into table with no index")) {
        g.exec(db, "BEGIN");
        g.exec(db, "CREATE TABLE z1(a INTEGER , b INTEGER , c TEXT );");
        let mut st = g.prepare(
            db,
            &format!("INSERT INTO z1 VALUES(?1,?2,?3); --  {n} times"),
        );
        for i in 1..=n {
            let x1 = swizzle(i, maxb);
            st.bind_int(1, x1 as i64);
            st.bind_int(2, i as i64);
            st.bind_text(3, name_of(&mut znum, x1));
            g.run(&mut st);
        }
        g.exec(db, "COMMIT");
        g.end_test();
    }

    if g.begin_test(110, &format!("{n} ordered INSERTS with one index/PK")) {
        g.exec(db, "BEGIN");
        g.exec(
            db,
            "CREATE TABLE z2(a INTEGER  UNIQUE, b INTEGER , c TEXT ) ",
        );
        let mut st = g.prepare(
            db,
            &format!("INSERT INTO z2 VALUES(?1,?2,?3); -- {n} times"),
        );
        for i in 1..=n {
            let x1 = swizzle(i, maxb);
            st.bind_int(1, i as i64);
            st.bind_int(2, x1 as i64);
            st.bind_text(3, name_of(&mut znum, x1));
            g.run(&mut st);
        }
        g.exec(db, "COMMIT");
        g.end_test();
    }

    if g.begin_test(120, &format!("{n} unordered INSERTS with one index/PK")) {
        g.exec(db, "BEGIN");
        g.exec(
            db,
            "CREATE TABLE t3(a INTEGER  UNIQUE, b INTEGER , c TEXT ) ",
        );
        let mut st = g.prepare(
            db,
            &format!("INSERT INTO t3 VALUES(?1,?2,?3); -- {n} times"),
        );
        for i in 1..=n {
            let x1 = swizzle(i, maxb);
            st.bind_int(2, i as i64);
            st.bind_int(1, x1 as i64);
            st.bind_text(3, name_of(&mut znum, x1));
            g.run(&mut st);
        }
        g.exec(db, "COMMIT");
        g.end_test();
    }

    n = 25;
    if g.begin_test(130, &format!("{n} SELECTS, numeric BETWEEN, unindexed")) {
        g.exec(db, "BEGIN");
        let mut st = g.prepare(db, &format!(
            "SELECT count(*), avg(b), sum(length(c)), group_concat(c) FROM z1\n WHERE b BETWEEN ?1 AND ?2; -- {n} times"
        ));
        for _ in 1..=n {
            let x1 = g.random() % maxb;
            let x2 = g.random() % 10 + sz / 5000 + x1;
            st.bind_int(1, x1 as i32 as i64);
            st.bind_int(2, x2 as i32 as i64);
            g.run(&mut st);
        }
        g.exec(db, "COMMIT");
        g.end_test();
    }

    // Tests 140/142/145: LIKE patterns '%<name of i>%'.
    let like_tests: [(u32, &str, &str); 3] = [
        (
            140,
            "SELECTS, LIKE, unindexed",
            "SELECT count(*), avg(b), sum(length(c)), group_concat(c) FROM z1\n WHERE c LIKE ?1;",
        ),
        (
            142,
            "SELECTS w/ORDER BY, unindexed",
            "SELECT a, b, c FROM z1 WHERE c LIKE ?1\n ORDER BY a;",
        ),
        (
            145,
            "SELECTS w/ORDER BY and LIMIT, unindexed",
            "SELECT a, b, c FROM z1 WHERE c LIKE ?1\n ORDER BY a LIMIT 10;",
        ),
    ];
    for (num, title, sql) in like_tests {
        n = 10;
        if g.begin_test(num, &format!("{n} {title}")) {
            g.exec(db, "BEGIN");
            let mut st = g.prepare(db, &format!("{sql} -- {n} times"));
            for i in 1..=n {
                let _ = g.random();
                // speedtest1 writes '%' + name, then overwrites the name's last
                // character with '%' and binds len+1 bytes.
                let mut pat = String::from("%");
                numbername(i, &mut pat);
                pat.pop();
                pat.push('%');
                st.bind_text(1, &pat);
                g.run(&mut st);
            }
            g.exec(db, "COMMIT");
            g.end_test();
        }
    }

    if g.begin_test(150, "CREATE INDEX five times") {
        g.exec(db, "BEGIN;");
        g.exec(db, "CREATE UNIQUE INDEX t1b ON z1(b);");
        g.exec(db, "CREATE INDEX t1c ON z1(c);");
        g.exec(db, "CREATE UNIQUE INDEX t2b ON z2(b);");
        g.exec(db, "CREATE INDEX t2c ON z2(c DESC);");
        g.exec(db, "CREATE INDEX t3bc ON t3(b,c);");
        g.exec(db, "COMMIT;");
        g.end_test();
    }

    n = sz / 5;
    if g.begin_test(160, &format!("{n} SELECTS, numeric BETWEEN, indexed")) {
        g.exec(db, "BEGIN");
        let mut st = g.prepare(db, &format!(
            "SELECT count(*), avg(b), sum(length(c)), group_concat(a) FROM z1\n WHERE b BETWEEN ?1 AND ?2; -- {n} times"
        ));
        for _ in 1..=n {
            let x1 = g.random() % maxb;
            let x2 = g.random() % 10 + sz / 5000 + x1;
            st.bind_int(1, x1 as i32 as i64);
            st.bind_int(2, x2 as i32 as i64);
            g.run(&mut st);
        }
        g.exec(db, "COMMIT");
        g.end_test();
    }

    n = sz / 5;
    if g.begin_test(161, &format!("{n} SELECTS, numeric BETWEEN, PK")) {
        g.exec(db, "BEGIN");
        let mut st = g.prepare(db, &format!(
            "SELECT count(*), avg(b), sum(length(c)), group_concat(a) FROM z2\n WHERE a BETWEEN ?1 AND ?2; -- {n} times"
        ));
        for _ in 1..=n {
            let x1 = g.random() % maxb;
            let x2 = g.random() % 10 + sz / 5000 + x1;
            st.bind_int(1, x1 as i32 as i64);
            st.bind_int(2, x2 as i32 as i64);
            g.run(&mut st);
        }
        g.exec(db, "COMMIT");
        g.end_test();
    }

    n = sz / 5;
    if g.begin_test(170, &format!("{n} SELECTS, text BETWEEN, indexed")) {
        g.exec(db, "BEGIN");
        let mut st = g.prepare(db, &format!(
            "SELECT count(*), avg(b), sum(length(c)), group_concat(a) FROM z1\n WHERE c BETWEEN ?1 AND (?1||'~'); -- {n} times"
        ));
        for i in 1..=n {
            let x1 = swizzle(i, maxb);
            znum.clear();
            numbername(x1, &mut znum);
            st.bind_text(1, &znum);
            g.run(&mut st);
        }
        g.exec(db, "COMMIT");
        g.end_test();
    }

    n = sz;
    if g.begin_test(180, &format!("{n} INSERTS with three indexes")) {
        g.exec(db, "BEGIN");
        g.exec(
            db,
            "CREATE TABLE t4(\n  a INTEGER  UNIQUE,\n  b INTEGER ,\n  c TEXT \n) ",
        );
        g.exec(db, "CREATE INDEX t4b ON t4(b)");
        g.exec(db, "CREATE INDEX t4c ON t4(c)");
        g.exec(db, "INSERT INTO t4 SELECT * FROM z1");
        g.exec(db, "COMMIT");
        g.end_test();
    }

    if g.begin_test(190, "DELETE and REFILL one table") {
        g.exec(db, "DELETE FROM z2;");
        g.exec(db, "INSERT INTO z2 SELECT * FROM z1;");
        g.end_test();
    }

    if g.begin_test(200, "VACUUM") {
        g.exec(db, "VACUUM");
        g.end_test();
    }

    if g.begin_test(210, "ALTER TABLE ADD COLUMN, and query") {
        g.exec(db, "ALTER TABLE z2 ADD COLUMN d INT DEFAULT 123");
        g.exec(db, "SELECT sum(d) FROM z2");
        g.end_test();
    }

    n = sz / 5;
    if g.begin_test(230, &format!("{n} UPDATES, numeric BETWEEN, indexed")) {
        g.exec(db, "BEGIN");
        let mut st = g.prepare(
            db,
            &format!("UPDATE z2 SET d=b*2 WHERE b BETWEEN ?1 AND ?2; -- {n} times"),
        );
        for _ in 1..=n {
            let x1 = g.random() % maxb;
            let x2 = g.random() % 10 + sz / 5000 + x1;
            st.bind_int(1, x1 as i32 as i64);
            st.bind_int(2, x2 as i32 as i64);
            g.run(&mut st);
        }
        g.exec(db, "COMMIT");
        g.end_test();
    }

    n = sz;
    if g.begin_test(240, &format!("{n} UPDATES of individual rows")) {
        g.exec(db, "BEGIN");
        let mut st = g.prepare(db, &format!("UPDATE z2 SET d=b*3 WHERE a=?1; -- {n} times"));
        for _ in 1..=n {
            let x1 = g.random() % sz + 1;
            st.bind_int(1, x1 as i32 as i64);
            g.run(&mut st);
        }
        g.exec(db, "COMMIT");
        g.end_test();
    }

    if g.begin_test(250, &format!("One big UPDATE of the whole {sz}-row table")) {
        g.exec(db, "UPDATE z2 SET d=b*4");
        g.end_test();
    }

    if g.begin_test(260, "Query added column after filling") {
        g.exec(db, "SELECT sum(d) FROM z2");
        g.end_test();
    }

    n = sz / 5;
    if g.begin_test(270, &format!("{n} DELETEs, numeric BETWEEN, indexed")) {
        g.exec(db, "BEGIN");
        let mut st = g.prepare(
            db,
            &format!("DELETE FROM z2 WHERE b BETWEEN ?1 AND ?2; -- {n} times"),
        );
        for _ in 1..=n {
            let x1 = g.random() % maxb + 1;
            let x2 = g.random() % 10 + sz / 5000 + x1;
            st.bind_int(1, x1 as i32 as i64);
            st.bind_int(2, x2 as i32 as i64);
            g.run(&mut st);
        }
        g.exec(db, "COMMIT");
        g.end_test();
    }

    n = sz;
    if g.begin_test(280, &format!("{n} DELETEs of individual rows")) {
        g.exec(db, "BEGIN");
        let mut st = g.prepare(db, &format!("DELETE FROM t3 WHERE a=?1; -- {n} times"));
        for _ in 1..=n {
            let x1 = g.random() % sz + 1;
            st.bind_int(1, x1 as i32 as i64);
            g.run(&mut st);
        }
        g.exec(db, "COMMIT");
        g.end_test();
    }

    if g.begin_test(290, &format!("Refill two {sz}-row tables using REPLACE")) {
        g.exec(db, "REPLACE INTO z2(a,b,c) SELECT a,b,c FROM z1");
        g.exec(db, "REPLACE INTO t3(a,b,c) SELECT a,b,c FROM z1");
        g.end_test();
    }

    if g.begin_test(300, &format!("Refill a {sz}-row table using (b&1)==(a&1)")) {
        g.exec(db, "DELETE FROM z2;");
        g.exec(
            db,
            "INSERT INTO z2(a,b,c)\n SELECT a,b,c FROM z1  WHERE (b&1)==(a&1);",
        );
        g.exec(
            db,
            "INSERT INTO z2(a,b,c)\n SELECT a,b,c FROM z1  WHERE (b&1)<>(a&1);",
        );
        g.end_test();
    }

    n = sz / 5;
    if g.begin_test(310, &format!("{n} four-ways joins")) {
        g.exec(db, "BEGIN");
        let mut st = g.prepare(
            db,
            "SELECT z1.c FROM z1, z2, t3, t4\n WHERE t4.a BETWEEN ?1 AND ?2\n   AND t3.a=t4.b\n   AND z2.a=t3.b\n   AND z1.c=z2.c;",
        );
        for _ in 1..=n {
            let x1 = g.random() % sz + 1;
            let x2 = g.random() % 10 + x1 + 4;
            st.bind_int(1, x1 as i32 as i64);
            st.bind_int(2, x2 as i32 as i64);
            g.run(&mut st);
        }
        g.exec(db, "COMMIT");
        g.end_test();
    }

    if g.begin_test(320, "subquery in result set") {
        let mut st = g.prepare(
            db,
            "SELECT sum(a), max(c),\n       avg((SELECT a FROM z2 WHERE 5+z2.b=z1.b) AND rowid<?1), max(c)\n FROM z1 WHERE rowid<?1;",
        );
        st.bind_int(1, (est_square_root(g.sz_test as i32) * 50) as i64);
        g.run(&mut st);
        g.end_test();
    }

    sz = g.sz_test * 700;
    n = sz;
    maxb = roundup_allones(sz / 3);
    if g.begin_test(400, &format!("{n} REPLACE ops on an IPK")) {
        g.exec(db, "BEGIN");
        g.exec(db, "CREATE TABLE t5(a INTEGER PRIMARY KEY, b );");
        let mut st = g.prepare(db, &format!("REPLACE INTO t5 VALUES(?1,?2); --  {n} times"));
        for i in 1..=n {
            let x1 = swizzle(i, maxb);
            st.bind_int(1, x1 as i64);
            st.bind_text(2, name_of(&mut znum, i));
            g.run(&mut st);
        }
        g.exec(db, "COMMIT");
        g.end_test();
    }

    if g.begin_test(410, &format!("{n} SELECTS on an IPK")) {
        let mut st = g.prepare(db, &format!("SELECT b FROM t5 WHERE a=?1; --  {n} times"));
        for i in 1..=n {
            let x1 = swizzle(i, maxb);
            st.bind_int(1, x1 as i64);
            g.run(&mut st);
        }
        g.end_test();
    }

    if g.begin_test(500, &format!("{n} REPLACE on TEXT PK")) {
        g.exec(db, "BEGIN");
        g.exec(db, "CREATE TABLE t6(a TEXT PRIMARY KEY, b )WITHOUT ROWID;");
        let mut st = g.prepare(db, &format!("REPLACE INTO t6 VALUES(?1,?2); --  {n} times"));
        for i in 1..=n {
            let x1 = swizzle(i, maxb);
            st.bind_int(2, i as i64);
            st.bind_text(1, name_of(&mut znum, x1));
            g.run(&mut st);
        }
        g.exec(db, "COMMIT");
        g.end_test();
    }

    if g.begin_test(510, &format!("{n} SELECTS on a TEXT PK")) {
        let mut st = g.prepare(db, &format!("SELECT b FROM t6 WHERE a=?1; --  {n} times"));
        for i in 1..=n {
            let x1 = swizzle(i, maxb);
            st.bind_text(1, name_of(&mut znum, x1));
            g.run(&mut st);
        }
        g.end_test();
    }

    if g.begin_test(520, &format!("{n} SELECT DISTINCT")) {
        g.exec(db, "SELECT DISTINCT b FROM t5;");
        g.exec(db, "SELECT DISTINCT b FROM t6;");
        g.end_test();
    }

    if g.begin_test(980, "PRAGMA integrity_check") {
        g.exec(db, "PRAGMA integrity_check");
        g.end_test();
    }

    if g.begin_test(990, "ANALYZE") {
        g.exec(db, "ANALYZE");
        g.end_test();
    }
}

fn main() {
    let mut size = 100u32;
    let mut memdb = false;
    let mut journal: Option<String> = None;
    let mut verify = false;
    let mut output: Option<String> = None;
    let mut skip = Vec::new();
    let mut only = Vec::new();
    let mut db_name: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let opt = a.trim_start_matches('-');
        if a.starts_with('-') {
            match opt {
                "size" => {
                    size = args
                        .next()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or_else(|| fatal("--size needs a positive integer"))
                }
                "memdb" => memdb = true,
                "journal" => {
                    journal = Some(
                        args.next()
                            .unwrap_or_else(|| fatal("--journal needs a mode")),
                    )
                }
                "verify" => verify = true,
                "output" => {
                    output = Some(
                        args.next()
                            .unwrap_or_else(|| fatal("--output needs a file name")),
                    );
                    verify = true;
                }
                "skip" | "only" => {
                    let list = if opt == "skip" { &mut skip } else { &mut only };
                    for t in args.next().unwrap_or_default().split(',') {
                        match t.trim().parse() {
                            Ok(n) => list.push(n),
                            Err(_) => {
                                fatal(&format!("{a} needs a comma-separated list of test numbers"))
                            }
                        }
                    }
                }
                "testset" => {
                    let t = args.next().unwrap_or_default();
                    if t != "main" {
                        fatal("only --testset main is ported");
                    }
                }
                "help" | "h" => {
                    println!(
                        "Usage: speedtest1 [--size N] [--memdb] [--journal M] [--verify] [--output FILE] [--skip N,..] [--only N,..] [DBFILE]"
                    );
                    return;
                }
                _ => fatal(&format!("unknown option: {a}")),
            }
        } else {
            db_name = Some(a);
        }
    }
    let db = match db_name {
        Some(path) if !memdb => {
            for suffix in ["", "-journal", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{path}{suffix}"));
            }
            Connection::create(&path)
        }
        _ => Connection::open_memory(),
    };
    let db = db.unwrap_or_else(|e| fatal(&format!("Cannot open database: {e}")));
    let mut g = Speedtest {
        db,
        t: Tester {
            sz_test: size.max(1),
            verify,
            skip,
            only,
            x: 0,
            y: 0,
            start: Instant::now(),
            total_ms: 0,
            test_no: 0,
            hash: Hash::new(),
            n_res_byte: 0,
            result: Vec::new(),
            buf: String::new(),
        },
    };
    if let Some(path) = output {
        match std::fs::File::create(&path) {
            Ok(f) => g.t.hash.out = Some(std::io::BufWriter::new(f)),
            Err(e) => fatal(&format!("cannot open \"{path}\" for writing: {e}")),
        }
    }
    // speedtest1's `--journal M`: `PRAGMA journal_mode=M` before the tests.
    if let Some(m) = &journal
        && let Err(e) = g.db.execute(&format!("PRAGMA journal_mode={m}"))
    {
        fatal(&format!("SQL error: {e}\nPRAGMA journal_mode={m}"));
    }
    println!("       Begin testset \"main\"");
    testset_main(&mut g);
    g.t.final_report();
}
