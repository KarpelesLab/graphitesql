//! Parity gates for the FTS3 tokenizers on the VM (`simple`, `porter`,
//! `unicode61`, through the `fts3tokenize` module) and `fts3_tokenizer()`:
//! each script runs through the real `sqlite3` (3.55.0) shell and the
//! `graphitesql` shell with `GRAPHITESQL_VM=1`, on fresh databases, and
//! the two outputs must be identical — results, error messages and
//! `EXPLAIN QUERY PLAN`.

#![cfg(feature = "std")]

use std::path::PathBuf;
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

fn tmpdb(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("graphitesql_vm_parity_fts3tokenize");
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(format!("{tag}_{}.db", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

/// Run `script` through `cmd` on `db`: stdout and stderr.
fn run(cmd: &str, vm: bool, db: &PathBuf, script: &str) -> String {
    use std::io::Write;
    let mut c = Command::new(cmd);
    c.arg(db);
    if vm {
        c.env("GRAPHITESQL_VM", "1");
    }
    let mut child = c
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn check(tag: &str, script: &str) {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 not available; skipping");
        return;
    }
    let a = tmpdb(&format!("{tag}_a"));
    let b = tmpdb(&format!("{tag}_b"));
    let want = run("sqlite3", false, &a, script);
    let got = run(env!("CARGO_BIN_EXE_graphitesql"), true, &b, script);
    let _ = std::fs::remove_file(&a);
    let _ = std::fs::remove_file(&b);
    if want != got {
        let w: Vec<&str> = want.lines().collect();
        let g: Vec<&str> = got.lines().collect();
        let i = w
            .iter()
            .zip(&g)
            .position(|(x, y)| x != y)
            .unwrap_or(w.len().min(g.len()));
        panic!(
            "{tag}: output differs at line {i}\n sqlite3: {:?}\n graphite: {:?}\n--- sqlite3:\n{want}\n--- graphite:\n{got}",
            w.get(i),
            g.get(i)
        );
    }
}

/// A text covering ASCII punctuation, digits, mixed case, accented Latin,
/// Greek, Cyrillic, CJK, combining marks and a long token.
const MIXED: &str = "The QUICK brown-fox''s 2nd jump, (über) Ärger café naïve \
    résumé Ωmega Σίσυφος Москва 東京タワー e\u{301}cole a\u{300}\u{301}b x_y \
    don''t co-operate 3.14159 abcdefghijklmnopqrstuvwxyzabcdefghijklmnop \
    \u{2003}em\u{2003}space ǅungla ﬁnance ＡＢＣ 𐐀𐐁";

/// Words exercising each step of the Porter stemmer.
const PORTER_WORDS: &str = "caresses ponies ties caress cats feed agreed \
    plastered bled motoring sing conflated troubled sized hopping tanned \
    falling hissing fizzed failing filing happy sky relational conditional \
    rational valenci hesitanci digitizer conformabli radicalli differentli \
    vileli analogousli vietnamization predication operator feudalism \
    decisiveness hopefulness callousness formaliti sensitiviti sensibiliti \
    triplicate formative formalize electriciti electrical hopeful goodness \
    revival allowance inference airliner gyroscopic adjustable defensible \
    irritant replacement adjustment dependent adoption homologou communism \
    activate angulariti homologous effective bowdlerize probate rate cease \
    controll roll generalizations oscillators trouble trouble troubling \
    yes yay says sky skies dying lying tying eyeing abc ab a \
    abcdefghijklmnopqrstu abcdefghijklmnopqrst x1234567 ABCdef12345678 \
    aaaaaaaaaaaaaaaaaaaaaaaaaaaa abcdefghijklmnopqrstuvwxyz0123 \
    MiXeD CaSe Running JUMPS crises bus gas this hiss fuss \
    probability ability ableness rationalism ionization bowed bowing \
    ys yy syzygy rhythms crwth";

#[test]
fn fts3tokenize_simple() {
    let script = format!(
        "CREATE VIRTUAL TABLE t1 USING fts3tokenize;\n\
         SELECT rowid, * FROM t1 WHERE input = '{MIXED}';\n\
         CREATE VIRTUAL TABLE t2 USING fts3tokenize(simple);\n\
         SELECT rowid, token, start, end, position FROM t2 WHERE input = 'Hello,  World!! x';\n\
         CREATE VIRTUAL TABLE t3 USING fts3tokenize(simple, 'x');\n\
         SELECT * FROM t3 WHERE input = 'axbxc d';\n\
         CREATE VIRTUAL TABLE t4 USING fts3tokenize('simple', 'ignored', 'xy');\n\
         SELECT rowid, * FROM t4 WHERE input = 'axbyc d yyxx e';\n\
         CREATE VIRTUAL TABLE t5 USING fts3tokenize(simple, '', '');\n\
         SELECT rowid, * FROM t5 WHERE input = 'all one token';\n\
         SELECT * FROM fts3tokenize WHERE input = 'eponymous Table';\n\
         SELECT rowid, * FROM t1 WHERE input = NULL;\n\
         SELECT rowid, * FROM t1 WHERE input = 12.5;\n\
         SELECT rowid, * FROM t1 WHERE input = 42;\n\
         SELECT rowid, * FROM t1 WHERE input = x'616263206465';\n\
         SELECT rowid, * FROM t1 WHERE input = '';\n\
         SELECT rowid, * FROM t1 WHERE input = '   ...   ';\n\
         SELECT * FROM t1 WHERE input = 'abc' AND input = 'def';\n\
         SELECT count(*), max(position) FROM t1 WHERE input = '{MIXED}';\n"
    );
    check("simple", &script);
}

#[test]
fn fts3tokenize_porter() {
    let script = format!(
        "CREATE VIRTUAL TABLE p USING fts3tokenize(porter);\n\
         SELECT rowid, * FROM p WHERE input = '{PORTER_WORDS}';\n\
         SELECT token FROM p WHERE input = '{MIXED}';\n\
         CREATE VIRTUAL TABLE p2 USING fts3tokenize(porter, 'ignored', 'args');\n\
         SELECT token, start, end FROM p2 WHERE input = 'connections_connected x-ray';\n"
    );
    check("porter", &script);
}

#[test]
fn fts3tokenize_unicode61() {
    let script = format!(
        "CREATE VIRTUAL TABLE u USING fts3tokenize(unicode61);\n\
         SELECT rowid, * FROM u WHERE input = '{MIXED}';\n\
         CREATE VIRTUAL TABLE u0 USING fts3tokenize(unicode61, 'remove_diacritics=0');\n\
         SELECT token, start, end FROM u0 WHERE input = '{MIXED}';\n\
         CREATE VIRTUAL TABLE u2 USING fts3tokenize(unicode61, \"remove_diacritics=2\");\n\
         SELECT token, start, end FROM u2 WHERE input = '{MIXED}';\n\
         CREATE VIRTUAL TABLE uc USING fts3tokenize(unicode61, 'tokenchars=-''_', 'separators=xé');\n\
         SELECT token, start, end FROM uc WHERE input = '{MIXED}';\n\
         CREATE VIRTUAL TABLE ud USING fts3tokenize(unicode61, 'tokenchars=\u{301}a', 'separators=b ');\n\
         SELECT token, start, end FROM ud WHERE input = 'xa\u{301}by abc';\n\
         CREATE VIRTUAL TABLE um USING fts3tokenize(unicode61, 'remove_diacritics=2', 'remove_diacritics=1');\n\
         SELECT token FROM um WHERE input = 'ǅ ḉ ố ǘ';\n\
         SELECT token FROM u2 WHERE input = 'ǅ ḉ ố ǘ';\n\
         SELECT hex(token), start, end, position FROM u WHERE input = CAST(x'61c3a9ff62c0af63e0808064eda080650aedbfbf66efbfbe67f4908080686c' AS TEXT);\n\
         SELECT hex(token), start, end FROM u WHERE input = CAST(x'61f8888080808062fe8181818181818163' AS TEXT);\n\
         SELECT hex(token), start, end FROM u WHERE input = CAST(x'80818283c0c1' AS TEXT);\n\
         SELECT hex(token), start, end FROM u WHERE input = CAST(x'41004200c3' AS TEXT);\n\
         SELECT hex(token), start, end FROM fts3tokenize WHERE input = CAST(x'41c3a94200' AS TEXT);\n"
    );
    check("unicode61", &script);
}

#[test]
fn fts3tokenize_errors_and_plans() {
    let script = "\
CREATE VIRTUAL TABLE e1 USING fts3tokenize(nosuch);
CREATE VIRTUAL TABLE e2 USING fts3tokenize(Porter);
CREATE VIRTUAL TABLE e3 USING fts3tokenize(unicode61, 'bad');
CREATE VIRTUAL TABLE e4 USING fts3tokenize(unicode61, 'remove_diacritics=3');
CREATE VIRTUAL TABLE e5 USING fts3tokenize(simple, 'a', 'é');
CREATE VIRTUAL TABLE e6 USING fts3tokenize('');
CREATE VIRTUAL TABLE e7 USING fts3tokenize([porter]);
SELECT token FROM e7 WHERE input = 'jumping';
CREATE VIRTUAL TABLE t USING fts3tokenize;
SELECT * FROM t;
SELECT * FROM t WHERE input > 'a';
SELECT * FROM t WHERE input LIKE 'a';
EXPLAIN QUERY PLAN SELECT * FROM t WHERE input = 'x';
EXPLAIN QUERY PLAN SELECT * FROM t WHERE input > 'x';
EXPLAIN QUERY PLAN SELECT * FROM t WHERE token = 'x';
EXPLAIN QUERY PLAN SELECT * FROM t WHERE input = 'a b' AND token = 'b';
SELECT * FROM t WHERE input = 'a b' AND token = 'b';
SELECT * FROM t WHERE token = 'b' AND input = 'a b c b';
SELECT x.value, t.token FROM (SELECT 'one two' AS value UNION ALL SELECT 'three') AS x, t WHERE t.input = x.value;
INSERT INTO t(input) VALUES('x');
DELETE FROM t;
DROP TABLE t;
SELECT * FROM t WHERE input = 'gone';
SELECT name FROM pragma_module_list WHERE name = 'fts3tokenize';
";
    check("errors", script);
}

#[test]
fn fts3_tokenizer_function() {
    let script = "\
SELECT fts3_tokenizer('simple') IS NULL, fts3_tokenizer('porter') IS NULL, fts3_tokenizer('unicode61') IS NULL;
SELECT fts3_tokenizer('Simple');
SELECT fts3_tokenizer('nosuch');
SELECT fts3_tokenizer(NULL);
SELECT fts3_tokenizer(12);
SELECT fts3_tokenizer('icu');
SELECT fts3_tokenizer(x'73696d706c6500ff');
SELECT fts3_tokenizer('simple', x'0000000000000000');
SELECT fts3_tokenizer('nosuch', 1);
SELECT fts3_tokenizer();
SELECT fts3_tokenizer(1, 2, 3);
SELECT typeof(fts3_tokenizer('simple'));
SELECT name, builtin, type, enc, narg, flags FROM pragma_function_list WHERE name = 'fts3_tokenizer' ORDER BY narg;
";
    check("function", script);
}
