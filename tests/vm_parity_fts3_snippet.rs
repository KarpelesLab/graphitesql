//! Parity gates for the FTS3/FTS4 auxiliary functions `snippet()`,
//! `offsets()` and `matchinfo()` (fts3_snippet.c) on the VM: each script
//! runs through the real `sqlite3` (3.55.0) shell and the `graphitesql`
//! shell with `GRAPHITESQL_VM=1`, on fresh databases, and the two outputs
//! must be identical (results and error messages).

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
    let dir = std::env::temp_dir().join("graphitesql_vm_parity_fts3_snippet");
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(format!("{tag}_{}.db", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

/// Run `script` through `cmd` on `db`; stdout and stderr, `vtab:` P4s
/// normalized.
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
    let s = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let mut r = String::new();
    let mut rest = s.as_str();
    while let Some(i) = rest.find("vtab:") {
        r.push_str(&rest[..i + 5]);
        rest = &rest[i + 5..];
        let n = rest
            .find(|c: char| !c.is_ascii_hexdigit() && c != 'x')
            .unwrap_or(rest.len());
        r.push('X');
        rest = &rest[n..];
    }
    r.push_str(rest);
    r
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
        let dir = std::env::temp_dir().join("graphitesql_vm_parity_fts3_snippet");
        let _ = std::fs::write(dir.join(format!("{tag}.sql")), script);
        let w: Vec<&str> = want.lines().collect();
        let g: Vec<&str> = got.lines().collect();
        let i = w
            .iter()
            .zip(&g)
            .position(|(x, y)| x != y)
            .unwrap_or(w.len().min(g.len()));
        panic!(
            "{tag}: output differs at line {i}\n sqlite3: {:?}\n graphite: {:?}",
            w.get(i),
            g.get(i)
        );
    }
}

#[test]
fn snippet_forms() {
    check(
        "snippet_forms",
        r#"CREATE VIRTUAL TABLE t USING fts4(a, b);
INSERT INTO t VALUES('the quick brown fox jumps over the lazy dog', 'a stitch in time saves nine');
INSERT INTO t VALUES('all that glitters is not gold', 'the early bird catches the worm');
INSERT INTO t VALUES('fox and hound and fox again', 'brown dog brown fox');
INSERT INTO t VALUES(NULL, 'only b column fox');
INSERT INTO t VALUES('', 'empty a');
SELECT rowid, snippet(t) FROM t WHERE t MATCH 'fox';
SELECT rowid, snippet(t, '[', ']') FROM t WHERE t MATCH 'fox';
SELECT rowid, snippet(t, '[', ']', '...') FROM t WHERE t MATCH 'brown';
SELECT rowid, snippet(t, '[', ']', '...', 1) FROM t WHERE t MATCH 'brown';
SELECT rowid, snippet(t, '[', ']', '...', 0, 3) FROM t WHERE t MATCH 'brown fox';
SELECT rowid, snippet(t, '[', ']', '...', -1, -3) FROM t WHERE t MATCH 'brown fox';
SELECT rowid, snippet(t, '[', ']', '...', -1, 0) FROM t WHERE t MATCH 'fox';
SELECT rowid, snippet(t, '[', ']', '...', 5) FROM t WHERE t MATCH 'fox';
SELECT rowid, snippet(t, '[', ']', '...', -1, 2) FROM t WHERE t MATCH 'quick dog';
SELECT rowid, snippet(t, '[', ']', '...', -1, 100) FROM t WHERE t MATCH 'quick OR worm';
SELECT rowid, snippet(t) FROM t WHERE t MATCH '"brown fox"';
SELECT rowid, snippet(t) FROM t WHERE t MATCH 'fox NEAR/2 hound';
SELECT rowid, snippet(t) FROM t WHERE t MATCH 'fox -hound';
SELECT rowid, snippet(t) FROM t WHERE t MATCH 'f*';
SELECT rowid, snippet(t) FROM t WHERE b MATCH 'fox';
"#,
    );
}

#[test]
fn offsets_forms() {
    check(
        "offsets_forms",
        r#"CREATE VIRTUAL TABLE t USING fts4(a, b);
INSERT INTO t VALUES('the quick brown fox jumps over the lazy dog', 'a stitch in time saves nine');
INSERT INTO t VALUES('all that glitters is not gold', 'the early bird catches the worm');
INSERT INTO t VALUES('fox and hound and fox again', 'brown dog brown fox');
INSERT INTO t VALUES(NULL, 'only b column fox');
INSERT INTO t VALUES('', 'empty a');
SELECT rowid, offsets(t) FROM t WHERE t MATCH 'fox';
SELECT rowid, offsets(t) FROM t WHERE t MATCH 'brown fox';
SELECT rowid, offsets(t) FROM t WHERE t MATCH '"brown fox" OR the';
SELECT rowid, offsets(t) FROM t WHERE t MATCH 'fox NEAR dog';
SELECT rowid, offsets(t) FROM t WHERE t MATCH 'f* OR t*';
"#,
    );
}

#[test]
fn matchinfo_formats() {
    check(
        "matchinfo_formats",
        r#"CREATE VIRTUAL TABLE t USING fts4(a, b);
INSERT INTO t VALUES('the quick brown fox jumps over the lazy dog', 'a stitch in time saves nine');
INSERT INTO t VALUES('all that glitters is not gold', 'the early bird catches the worm');
INSERT INTO t VALUES('fox and hound and fox again', 'brown dog brown fox');
INSERT INTO t VALUES(NULL, 'only b column fox');
INSERT INTO t VALUES('', 'empty a');
SELECT rowid, hex(matchinfo(t)) FROM t WHERE t MATCH 'fox';
SELECT rowid, hex(matchinfo(t, 'pcnalsxyb')) FROM t WHERE t MATCH 'brown fox';
SELECT rowid, hex(matchinfo(t, 'x')) FROM t WHERE t MATCH 'fox OR the';
SELECT rowid, hex(matchinfo(t, 's')) FROM t WHERE t MATCH 'brown fox dog';
SELECT rowid, hex(matchinfo(t, 'y')), hex(matchinfo(t,'b')) FROM t WHERE t MATCH 'fox NEAR/3 dog';
SELECT rowid, hex(matchinfo(t, 'pcx')), hex(matchinfo(t,'pc')) FROM t WHERE t MATCH 'fox';
SELECT rowid, hex(matchinfo(t, NULL)) FROM t WHERE t MATCH 'fox';
SELECT rowid, hex(matchinfo(t, 'z')) FROM t WHERE t MATCH 'fox';
SELECT rowid, hex(matchinfo(t, '')) FROM t WHERE t MATCH 'fox';
"#,
    );
}

#[test]
fn aux_function_errors() {
    check(
        "aux_function_errors",
        r#"CREATE VIRTUAL TABLE t USING fts4(a, b);
INSERT INTO t VALUES('the quick brown fox jumps over the lazy dog', 'a stitch in time saves nine');
INSERT INTO t VALUES('all that glitters is not gold', 'the early bird catches the worm');
INSERT INTO t VALUES('fox and hound and fox again', 'brown dog brown fox');
INSERT INTO t VALUES(NULL, 'only b column fox');
INSERT INTO t VALUES('', 'empty a');
SELECT snippet(t), offsets(t), hex(matchinfo(t)) FROM t;
SELECT snippet(t, 1,2,3,4,5,6) FROM t WHERE t MATCH 'fox';
SELECT snippet(1);
SELECT offsets(rowid) FROM t WHERE t MATCH 'fox';
SELECT matchinfo(t, 'p', 3) FROM t WHERE t MATCH 'fox';
"#,
    );
}

#[test]
fn fts3_table_matchinfo() {
    check(
        "fts3_table_matchinfo",
        r#"CREATE VIRTUAL TABLE t3 USING fts3(x, y);
INSERT INTO t3 VALUES('one two three', 'four five six');
INSERT INTO t3 VALUES('two two two', 'six six');
SELECT rowid, hex(matchinfo(t3, 'pcx')) FROM t3 WHERE t3 MATCH 'two OR six';
SELECT rowid, hex(matchinfo(t3, 'n')) FROM t3 WHERE t3 MATCH 'two';
SELECT rowid, hex(matchinfo(t3, 'l')) FROM t3 WHERE t3 MATCH 'two';
SELECT rowid, hex(matchinfo(t3, 'a')) FROM t3 WHERE t3 MATCH 'two';
SELECT rowid, hex(matchinfo(t3, 'sy')) FROM t3 WHERE t3 MATCH 'two six';
"#,
    );
}

#[test]
fn matchinfo_fts3_option() {
    check(
        "matchinfo_fts3_option",
        r#"CREATE VIRTUAL TABLE t4 USING fts4(x, matchinfo=fts3);
INSERT INTO t4 VALUES('alpha beta');
SELECT hex(matchinfo(t4, 'l')) FROM t4 WHERE t4 MATCH 'alpha';
SELECT hex(matchinfo(t4, 'na')) FROM t4 WHERE t4 MATCH 'alpha';
"#,
    );
}

#[test]
fn porter_unicode_offsets() {
    check(
        "porter_unicode_offsets",
        r#"CREATE VIRTUAL TABLE tp USING fts4(x, tokenize=porter);
INSERT INTO tp VALUES('running runners ran quickly — über cafés naïve');
SELECT offsets(tp), snippet(tp) FROM tp WHERE tp MATCH 'run*';
SELECT offsets(tp), snippet(tp) FROM tp WHERE tp MATCH 'runner';
CREATE VIRTUAL TABLE tu USING fts4(x, tokenize=unicode61);
INSERT INTO tu VALUES('Ünïcödé text with café and naïve résumé');
SELECT offsets(tu), snippet(tu) FROM tu WHERE tu MATCH 'cafe OR resume';
"#,
    );
}

#[test]
fn order_desc() {
    check(
        "order_desc",
        r#"CREATE VIRTUAL TABLE td USING fts4(x, order=desc);
INSERT INTO td VALUES('apple banana'); INSERT INTO td VALUES('banana cherry'); INSERT INTO td VALUES('apple cherry');
SELECT rowid, snippet(td), offsets(td), hex(matchinfo(td,'pcnalxyb')) FROM td WHERE td MATCH 'apple OR cherry';
SELECT rowid, snippet(td), hex(matchinfo(td,'x')) FROM td WHERE td MATCH 'apple OR cherry' ORDER BY rowid ASC;
"#,
    );
}

#[test]
fn languageid() {
    check(
        "languageid",
        r#"CREATE VIRTUAL TABLE tl USING fts4(x, languageid=lid);
INSERT INTO tl(x, lid) VALUES('hello world', 0); INSERT INTO tl(x, lid) VALUES('hello there', 1);
SELECT rowid, snippet(tl), hex(matchinfo(tl,'pcnx')) FROM tl WHERE tl MATCH 'hello' AND lid=1;
"#,
    );
}

#[test]
fn long_documents_fragments() {
    check(
        "long_documents_fragments",
        r#"CREATE VIRTUAL TABLE t USING fts4(a, b, c);
WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<300)
INSERT INTO t(rowid, a, b, c) SELECT i,
  'w' || (i % 7) || ' alpha ' || (i % 13) || ' beta, gamma; w' || (i%5) || ' delta ' || 'filler word ' || i || ' and more filler text to make it long enough here w' || (i%11) || '.',
  'zeta ' || (i % 3) || ' eta theta iota kappa lambda mu nu xi omicron pi rho sigma tau upsilon phi chi psi omega w' || (i%7),
  CASE WHEN i % 4 = 0 THEN NULL ELSE 'c column w1 text ' || i END
FROM n;
SELECT rowid, snippet(t) FROM t WHERE t MATCH 'w3 gamma' LIMIT 8;
SELECT rowid, snippet(t, '<', '>', '..', -1, 4) FROM t WHERE t MATCH 'w3 omega w1' LIMIT 8;
SELECT rowid, snippet(t, '<', '>', '..', -1, -5) FROM t WHERE t MATCH 'alpha OR omega OR w2' LIMIT 8;
SELECT rowid, snippet(t, '<', '>', '..', 2, 64) FROM t WHERE t MATCH 'w1' LIMIT 8;
SELECT rowid, offsets(t) FROM t WHERE t MATCH 'w1 OR w4' LIMIT 10;
SELECT rowid, offsets(t) FROM t WHERE t MATCH '"alpha 3"' LIMIT 10;
SELECT rowid, hex(matchinfo(t, 'pcnalsxyb')) FROM t WHERE t MATCH 'w1 w2' LIMIT 10;
SELECT rowid, hex(matchinfo(t, 'x')) FROM t WHERE t MATCH 'w1 NEAR/3 alpha' LIMIT 10;
SELECT rowid, hex(matchinfo(t)) FROM t WHERE t MATCH 'w1 OR (w2 -w3)' LIMIT 10;
SELECT count(*), sum(length(snippet(t))), sum(length(offsets(t))), sum(length(matchinfo(t,'pcnalsxyb'))) FROM t WHERE t MATCH 'w1 OR w2 OR omega';
SELECT rowid, hex(matchinfo(t, 'x')) FROM t WHERE t MATCH 'filler w5' ORDER BY rowid DESC LIMIT 5;
SELECT rowid, snippet(t), offsets(t) FROM t WHERE t MATCH 'a:w3 b:theta' LIMIT 5;
SELECT rowid, snippet(t) FROM t WHERE t MATCH 'w6 NEAR w0 NEAR alpha' LIMIT 5;
SELECT rowid, snippet(t), hex(matchinfo(t,'xy')) FROM t WHERE t MATCH 'alp* fil*' LIMIT 5;
SELECT rowid, snippet(t, '[', ']', '...', -1, 1) FROM t WHERE t MATCH 'kappa omega w1 w2 gamma' LIMIT 5;
INSERT INTO t(t) VALUES('optimize');
SELECT rowid, snippet(t), offsets(t), hex(matchinfo(t,'pcnalsx')) FROM t WHERE t MATCH 'w3 gamma' LIMIT 4;
BEGIN;
INSERT INTO t(rowid, a) VALUES(1000, 'pending w3 gamma row');
SELECT rowid, snippet(t), offsets(t), hex(matchinfo(t,'pcnalsx')) FROM t WHERE t MATCH 'w3 gamma' AND rowid > 290;
COMMIT;
"#,
    );
}

#[test]
fn deferred_tokens() {
    check(
        "deferred_tokens",
        r#"CREATE VIRTUAL TABLE big USING fts4(x);
WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<3000)
INSERT INTO big(x) SELECT 'common word everywhere ' || CASE WHEN i % 500 = 0 THEN 'rare ' ELSE '' END || 'common again ' || i FROM n;
SELECT rowid, snippet(big), offsets(big), hex(matchinfo(big, 'pcnaxyb')) FROM big WHERE big MATCH 'common rare';
SELECT rowid, hex(matchinfo(big, 'x')) FROM big WHERE big MATCH '"common word" rare';
SELECT rowid, snippet(big) FROM big WHERE big MATCH 'everywhere rare again';
"#,
    );
}
