//! The scalar functions over arguments of every type, differentially
//! against the `sqlite3` CLI: NULL, integers, reals (`1.5`, `-0.0`, huge),
//! an integer held in a REAL column (`MEM_IntReal`), numeric and other
//! texts, blobs and zero-blobs, and JSON. Each function runs on column
//! registers (one row per argument combination), on literal constants,
//! and on registers whose text form a previous call already produced, so
//! the `OP_Function` argument passing (values built from the registers, or
//! the registers' buffers lent to the call) is checked for every type.

#![cfg(feature = "std")]

use std::fmt::Write as _;
use std::io::Write as _;
use std::process::{Command, Stdio};

fn run(bin: &str, script: &str) -> (Vec<u8>, Vec<u8>) {
    let mut child = Command::new(bin)
        .arg(":memory:")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let s = script.as_bytes().to_vec();
    let w = std::thread::spawn(move || {
        let _ = stdin.write_all(&s);
    });
    let out = child.wait_with_output().unwrap();
    w.join().unwrap();
    (out.stdout, out.stderr)
}

/// The argument values (SQL literals).
const VALUES: &[&str] = &[
    "NULL",
    "0",
    "1",
    "-7",
    "9223372036854775807",
    "1.5",
    "-0.0",
    "2.0",
    "1e300",
    "'abc'",
    "' 1.5 '",
    "'12'",
    "''",
    "'\u{20ac} \u{bd}x'",
    "'x.y.z'",
    "x'00ff41'",
    "x''",
    "zeroblob(3)",
    "'[1,{\"a\":2}]'",
    "'{\"a\":[1,2],\"b\":\"s\"}'",
    "'4142'",
    "' 4a-4B '",
    "x'f9bfbf'",
    "x'e282ac41'",
    "'a'||char(0)||'b'",
    "-4.5",
    "'-2.5e1'",
    "100",
];

const UNARY: &[&str] = &[
    "abs",
    "ceil",
    "floor",
    "round",
    "trim",
    "ltrim",
    "rtrim",
    "upper",
    "lower",
    "length",
    "octet_length",
    "hex",
    "quote",
    "typeof",
    "unicode",
    "char",
    "sign",
    "sqrt",
    "likely",
    "unhex",
    "json_quote",
    "json_type",
    "json_valid",
    "json_array",
    "concat",
    "unistr_quote",
    "subtype",
    "zeroblob",
    "ln",
    "exp",
    "trunc",
    "degrees",
    "ceiling",
    "radians",
    "sin",
    "cos",
    "tan",
    "asin",
    "acos",
    "atan",
    "sinh",
    "cosh",
    "tanh",
    "asinh",
    "acosh",
    "atanh",
    "log",
    "log10",
    "log2",
];

const BINARY: &[&str] = &[
    "round",
    "trim",
    "ltrim",
    "rtrim",
    "substr",
    "instr",
    "nullif",
    "max",
    "min",
    "coalesce",
    "ifnull",
    "concat",
    "json_array",
    "printf",
    "format",
    "concat_ws",
    "pow",
    "mod",
    "atan2",
    "like",
    "glob",
    "unhex",
    "char",
    "log",
    "power",
    "replace",
];

const TERNARY: &[&str] = &[
    "substr",
    "replace",
    "iif",
    "concat_ws",
    "printf",
    "max",
    "min",
    "char",
    "concat",
];

fn script() -> String {
    let mut s = String::from(".mode quote\n.headers off\n");
    // Column registers: v.a is untyped, v.r has REAL affinity (3 is held
    // as an IntReal), v.t TEXT affinity (numbers become text).
    s.push_str("CREATE TABLE v(id INTEGER PRIMARY KEY, a, r REAL, t TEXT);\n");
    for (i, v) in VALUES.iter().enumerate() {
        let _ = writeln!(s, "INSERT INTO v VALUES({i}, {v}, {v}, {v});");
    }
    s.push_str("INSERT INTO v VALUES(100, 3, 3, 3);\n");
    s.push_str("CREATE TABLE w AS SELECT * FROM v WHERE id IN (0,1,5,6,9,10,11,12,15,17,100);\n");
    for f in UNARY {
        for col in ["a", "r", "t"] {
            let _ = writeln!(s, "SELECT '{f}', {col}, id, {f}({col}) FROM v ORDER BY id;");
        }
        // The text form of a number is kept in the register beside it
        // (`sqlite3VdbeMemStringify`): a later call reads both.
        let _ = writeln!(
            s,
            "SELECT '{f}2', id, length(a), {f}(a), upper(r), {f}(r) FROM v ORDER BY id;"
        );
        for v in VALUES {
            let _ = writeln!(s, "SELECT '{f}', {f}({v});");
        }
    }
    for f in BINARY {
        for (x, y) in [("a", "a"), ("r", "a"), ("a", "t"), ("t", "r")] {
            let _ = writeln!(
                s,
                "SELECT '{f}', p.id, q.id, {f}(p.{x}, q.{y}) FROM w p, w q ORDER BY 2, 3;"
            );
        }
        for v in ["1.5", "'abc'", "x'41'", "NULL", "2"] {
            let _ = writeln!(
                s,
                "SELECT '{f}', id, {f}(a, {v}), {f}({v}, r) FROM w ORDER BY id;"
            );
        }
    }
    for f in TERNARY {
        let _ = writeln!(
            s,
            "SELECT '{f}', p.id, q.id, {f}(p.a, q.r, p.t), {f}(q.t, '.', p.r) FROM w p, w q ORDER BY 2, 3;"
        );
    }
    // The functions of no argument (random()'s value differs).
    s.push_str("SELECT pi(), typeof(random()), round(pi(), 3), char(), concat_ws(',', NULL);\n");
    // A constant argument register converted by one row's call is read by
    // the next row's (its text form kept, its numeric affinity applied).
    s.push_str(
        "SELECT id, replace(a, 1, 2.5), concat(a, 1.5, x'41'), ceil(a) + ceil('2.5'), \
         unhex(a, 1), trim(a, 1.0), substr(a, '2', 1.0), instr(a, 1) FROM v ORDER BY id;\n",
    );
    // printf's conversions over every argument type (each argument read
    // once, as an integer, a double or a C string).
    s.push_str(
        "SELECT id, printf('%d|%s|%f|%q|%Q|%w|%c|%.3s|%5.2f|%x|%!.2s|%-6d|%lld|%g|%e', \
         a, a, a, a, a, a, a, t, r, a, t, a, r, a, t), format('%s %s %s', a, r, t), \
         printf(t, a, a), printf('%s%s', t) FROM v ORDER BY id;\n",
    );
    // The JSON constructors over every non-blob type (a JSON-subtyped
    // text is copied as it is), and their errors.
    s.push_str(
        "SELECT id, json_object('a', a, 'r', r, 't', t, 'j', json_array(a, r, t), t, CASE WHEN json_valid(t) THEN json(t) END), \
         json_array(a, r, t, json_object(), json('[1]')), json_object(t, a) FROM v \
         WHERE typeof(a) <> 'blob' AND t IS NOT NULL ORDER BY id;\n\
         SELECT json_object(a, 1) FROM v ORDER BY id;\n\
         SELECT json_array(a) FROM v ORDER BY id;\n\
         SELECT json_object('k', r) FROM v ORDER BY id;\n",
    );
    // The JSONB constructors (the JSON text translated to JSONB, with the
    // JSON subtype), of JSONB arguments too.
    s.push_str(
        "SELECT id, hex(jsonb_object('a', a, 'r', r, 't', t, 'j', jsonb_array(a, r, t))), \
         hex(jsonb_array(a, r, t, json_object(), json('[1]'), jsonb('[2]'))), \
         json(jsonb_array(r, t)), json_array(jsonb_array(1, a), jsonb_object('x', r)), \
         json_object('o', jsonb_object('k', t)), hex(jsonb_array()), hex(jsonb_object()) FROM v \
         WHERE typeof(a) <> 'blob' AND t IS NOT NULL ORDER BY id;\n\
         SELECT hex(jsonb_object(a, 1)) FROM v ORDER BY id;\n\
         SELECT hex(jsonb_array(a)) FROM v ORDER BY id;\n\
         SELECT hex(jsonb_object('k', r, 'j', jsonb_object('a', a))) FROM v ORDER BY id;\n",
    );
    // A function result fed to another, in one expression.
    s.push_str(
        "SELECT id, trim(round(r, 1)), substr(abs(a), 2), json_array(upper(a), hex(r)), \
         length(trim(t)), nullif(trim(a), a), max(trim(a), r) FROM v ORDER BY id;\n",
    );
    // min / max / nullif (sqlite3_result_value of an argument register)
    // under a collation other than BINARY, of JSON-subtyped arguments, of
    // equal numbers of either type, and of an IntReal argument whose copy a
    // table without affinity stores.
    s.push_str(
        "CREATE TABLE c(x TEXT COLLATE NOCASE, y);\n\
         INSERT INTO c VALUES('a','B'),('B','a'),('A','a'),(1,'1'),(2.5,'b'),(NULL,'a'),('b',x'62');\n\
         SELECT min(x, y), max(x, y), nullif(x, y), min(y, x), max(y, x COLLATE binary), \
         nullif(y COLLATE nocase, x), min(x, y, 'A'), max('b', x, y), nullif(x, 'A') FROM c;\n\
         SELECT json_array(max(json('[1]'), 0)), json_array(min(json('{\"a\":1}'), json('[2]'))), \
         json_array(nullif(json('[3]'), 1)), json_array(max(1, json('[1]'))), \
         json_array(min(json_extract('[7]', '$[0]'), 8));\n\
         CREATE TABLE m(v);\n\
         INSERT INTO m SELECT max(r, 0) FROM v WHERE id = 100;\n\
         INSERT INTO m SELECT min(r, 10) FROM v WHERE id = 100;\n\
         INSERT INTO m SELECT nullif(r, 0) FROM v WHERE id = 100;\n\
         SELECT v, typeof(v) FROM m;\n\
         SELECT max(1, 1.0), typeof(max(1, 1.0)), typeof(min(1, 1.0)), typeof(max(1.0, 1)), \
         typeof(min(1.0, 1)), min(-0.0, 0), max(0, -0.0), max(x'00', 'a', 1), min(x'00', 'a', 1), \
         max(zeroblob(2), x'0000'), typeof(min(zeroblob(2), x'0000')), \
         max(9223372036854775807, 9.3e18), min(9223372036854775807, 9223372036854775807.0), \
         nullif(9007199254740993, 9007199254740992.0), nullif(2, 2.0), nullif(2.0, 2), \
         nullif('a', 'A'), nullif(x'41', 'A'), nullif(zeroblob(1), x'00'), nullif(NULL, NULL);\n\
         SELECT id, min(r, a, 2), max(a, r, -1), nullif(r, a), nullif(a, 1.5) FROM v ORDER BY id;\n",
    );
    s
}

#[test]
fn scalar_functions_with_mixed_argument_types_match_sqlite3() {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let script = script();
    let (s_out, s_err) = run("sqlite3", &script);
    let (g_out, g_err) = run(env!("CARGO_BIN_EXE_graphitesql"), &script);
    let (s_out, g_out) = (
        String::from_utf8_lossy(&s_out),
        String::from_utf8_lossy(&g_out),
    );
    if s_out != g_out {
        let (sl, gl): (Vec<&str>, Vec<&str>) = (s_out.lines().collect(), g_out.lines().collect());
        let i = sl
            .iter()
            .zip(&gl)
            .position(|(a, b)| a != b)
            .unwrap_or(sl.len().min(gl.len()));
        panic!(
            "stdout differs at line {}:\n sqlite3:     {:?}\n graphitesql: {:?}",
            i + 1,
            sl.get(i),
            gl.get(i)
        );
    }
    assert_eq!(
        String::from_utf8_lossy(&g_err),
        String::from_utf8_lossy(&s_err),
        "stderr differs"
    );
    assert!(s_out.len() > 10_000);
}
