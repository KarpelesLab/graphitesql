//! The JSON functions over JSONB blobs that `jsonArgIsJsonb` takes but that
//! are not well formed: SQLite renders, looks up and returns such a blob
//! node by node (`jsonTranslateBlobToText`, `jsonLookupStep`,
//! `jsonReturnFromBlob`), copying some damage through and reporting other
//! damage as `malformed JSON`. Many blob shapes, checked against the
//! `sqlite3` oracle through both shells (stdout and stderr byte for byte).

#![cfg(feature = "std")]

use std::io::Write;
use std::process::{Command, Stdio};

fn run(bin: &str, script: &str) -> (String, String) {
    let mut child = Command::new(bin)
        .arg(":memory:")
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
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn assert_same(label: &str, script: &str) {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let s = run("sqlite3", script);
    let g = run(env!("CARGO_BIN_EXE_graphitesql"), script);
    assert_eq!(
        s, g,
        "{label}: output differs from sqlite3\nscript:\n{script}"
    );
}

/// Hand-picked damaged (and a few valid) JSONB blobs.
const FIXED: &[&str] = &[
    "1301",
    "13",
    "233132",
    "1341",
    "1441",
    "152e",
    "252d2e",
    "152d",
    "1622",
    "185c",
    "285c78",
    "485c783431",
    "1901",
    "1a22",
    "1701",
    "2b0000",
    "3b130100",
    "2c1761",
    "4c17611331",
    "3c176113",
    "1b0000",
    "00",
    "01",
    "02",
    "03",
    "05",
    "07",
    "0a",
    "0b",
    "0c",
    "10",
    "1100",
    "1d",
    "1e",
    "1f",
    "233078",
    "33307847",
    "4330783132",
    "2b0b0b",
    "3b2b1331",
    "2c1331",
    "5c1761176200",
    "1801",
    "1a01",
    "295c27",
    "395c0d0a",
    "495ce280a8",
    "295ce2",
    "1322",
    "23315d",
    "23312c",
    "135b",
    "137b",
    "137d",
    "33312c32",
    "2b1331",
    "37312c32",
    "177b",
    "27317d",
    "4c1a5c1761",
    "6b014b0b1a5c0b",
    "5c17012b1331",
    "5b11001a5c0b",
    "5b2b18221b0c",
    "29277822",
    "2a5c22",
    "3a5c5c22",
    "247830",
    "34307831",
    "442d3078",
    "543078474b",
    "15ff",
    "25312e",
    "352d2e35",
    "45312e6535",
    "1c1761",
    "2c2c",
    "3c1a611a62",
];

/// A few nested shapes from a fixed linear congruential generator.
fn generated() -> Vec<String> {
    const LEAVES: &[&[u8]] = &[
        b"\x00",
        b"\x01",
        b"\x02",
        b"\x13\x31",
        b"\x13\x01",
        b"\x13",
        b"\x17a",
        b"\x17\x01",
        b"\x18\"",
        b"\x1a\\",
        b"\x15.",
        b"\x34-.5",
        b"\x0b",
        b"\x0c",
        b"\x1f",
        b"\x13]",
        b"\x0d",
        b"\x0e",
        b"\x23\x30\x78",
        b"\x11\x00",
    ];
    let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
    let mut rnd = move |n: u64| {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) % n
    };
    fn node(rnd: &mut dyn FnMut(u64) -> u64, depth: u32, leaves: &[&[u8]]) -> Vec<u8> {
        if depth > 2 || rnd(2) == 0 {
            return leaves[rnd(leaves.len() as u64) as usize].to_vec();
        }
        let mut items = Vec::new();
        for _ in 0..rnd(4) {
            items.extend(node(rnd, depth + 1, leaves));
        }
        if !items.is_empty() && rnd(5) == 0 {
            items.pop();
        }
        let t = if rnd(2) == 0 { 11u8 } else { 12 };
        let mut out = if items.len() <= 11 {
            vec![t | ((items.len() as u8) << 4)]
        } else {
            vec![t | 0xc0, items.len() as u8]
        };
        out.extend(items);
        out
    }
    (0..60)
        .map(|_| {
            node(&mut rnd, 0, LEAVES)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect()
        })
        .collect()
}

fn blobs() -> Vec<String> {
    let mut v: Vec<String> = FIXED.iter().map(|s| s.to_string()).collect();
    v.extend(generated());
    v
}

fn sweep(label: &str, funcs: &[&str]) {
    let mut script = String::new();
    for b in blobs() {
        let lit = format!("x'{b}'");
        for f in funcs {
            let e = f.replace('B', &lit);
            script.push_str(&format!("SELECT typeof({e}), hex({e});\n"));
        }
    }
    assert_same(label, &script);
}

/// The document functions: rendering, path lookups, node values, types.
#[test]
fn damaged_jsonb_documents() {
    sweep(
        "damaged-docs",
        &[
            "json(B)",
            "jsonb(B)",
            "json_extract(B,'$')",
            "json_extract(B,'$[0]')",
            "json_extract(B,'$.a')",
            "json_extract(B,'$[0]','$[1]')",
            "jsonb_extract(B,'$[0]')",
            "B->'$'",
            "B->>'$'",
            "B->0",
            "B->>'a'",
            "json_type(B)",
            "json_type(B,'$[0]')",
            "json_type(B,'x')",
            "json_valid(B)",
            "json_valid(B,4)",
            "json_valid(B,8)",
            "json_error_position(B)",
            "json_array_length(B)",
            "json_array_length(B,'$[0]')",
            "json_array_length(B,'x')",
        ],
    );
}

/// `json_each` / `json_tree` over damaged blobs, with and without a ROOT.
#[test]
fn damaged_jsonb_table_functions() {
    sweep(
        "damaged-each",
        &[
            "(SELECT count(*)||group_concat(quote(value)||type||ifnull(atom,'n')||fullkey,',') FROM json_each(B))",
            "(SELECT count(*)||group_concat(quote(value)||type||fullkey,',') FROM json_tree(B))",
            "(SELECT count(*) FROM json_each(B,'$[0]'))",
            "(SELECT count(*) FROM json_tree(B,'$.a'))",
            "(SELECT count(*)||group_concat(hex(value)) FROM jsonb_each(B))",
            "(SELECT count(*)||group_concat(hex(value)||key||path,';') FROM jsonb_tree(B))",
            "(SELECT group_concat(key||'|'||path||'|'||fullkey,';') FROM json_tree(B,'$[0]'))",
            "(SELECT group_concat(quote(key)||'|'||path||'|'||fullkey||id||ifnull(parent,'n'),';') FROM json_tree(B,'$[1]'))",
        ],
    );
}

/// The value arguments (`jsonAppendSqlValue`): constructors, `json_quote`
/// and the aggregates, whose `jsonb_*` forms re-read the text they built.
#[test]
fn damaged_jsonb_values() {
    sweep(
        "damaged-values",
        &[
            "json_array(B)",
            "json_array(1,B)",
            "jsonb_array(B)",
            "json_object('a',B)",
            "jsonb_object('a',B)",
            "json_quote(B)",
            "(SELECT json_group_array(x) FROM (SELECT B x))",
            "(SELECT jsonb_group_array(x) FROM (SELECT B x))",
            "(SELECT json_group_object('k',x) FROM (SELECT B x))",
            "(SELECT jsonb_group_object('k',x) FROM (SELECT B x))",
            "(SELECT json_group_array(x) FROM (SELECT 1 x UNION ALL SELECT B))",
            "(SELECT group_concat(a,';') FROM (SELECT json_group_array(x) OVER (ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) a FROM (SELECT 1 x UNION ALL SELECT B UNION ALL SELECT '\"q,\"')))",
        ],
    );
}

/// The editors over damaged documents and with damaged values, and
/// `json_pretty`.
#[test]
fn damaged_jsonb_edits() {
    sweep(
        "damaged-edits",
        &[
            "json_set(B,'$[0]',1)",
            "jsonb_set(B,'$[0]',1)",
            "json_insert(B,'$[#]',1)",
            "json_replace(B,'$[0]',1)",
            "json_set(B,'$.a',1)",
            "json_remove(B,'$[0]')",
            "json_remove(B,'$')",
            "jsonb_remove(B,'$[0]')",
            "json_patch(B,'{}')",
            "jsonb_patch(B,'{}')",
            "json_patch('{}',B)",
            "json_patch('{\"a\":1}',B)",
            "json_set('{}','$.a',B)",
            "json_replace('[1]','$[0]',B)",
            "json_insert('[]','$[#]',B)",
            "json_array_insert('[1]','$[0]',B)",
            "jsonb_set('[]','$[#]',B)",
            "json_pretty(B)",
            "json_pretty(B,'--')",
        ],
    );
}

/// The editors run on the JSONB as json.c's do: a path step that cannot
/// apply is "not found" before its syntax is checked, a smaller value
/// overwrites in place with a widened header (`jsonBlobOverwrite`), and
/// `jsonb_*` results are those bytes.
#[test]
fn edits_follow_the_blob_walk() {
    let docs = [
        "'{}'",
        "'[1,2,3]'",
        "'{\"a\":1,\"b\":[1,2]}'",
        "'{\"a\":{\"b\":\"xyz\"}}'",
        "'[[1],[2,[3]]]'",
        "'{a:1,''b'':0x10}'",
        "jsonb('[[1],{\"a\":\"xyz\"}]')",
        "x'3b2b1331'",
    ];
    let paths = [
        "'$'",
        "'$[0]'",
        "'$[#]'",
        "'$[#-1]'",
        "'$.a'",
        "'$.a.b'",
        "'$.c.d'",
        "'$[0][0]'",
        "'$['",
        "'$.'",
        "NULL",
    ];
    let vals = ["1", "'t'", "json('[1,2]')", "x'1301'"];
    let mut script = String::new();
    for d in docs {
        for p in paths {
            for v in vals {
                for f in [
                    "json_set",
                    "json_insert",
                    "json_replace",
                    "json_array_insert",
                    "jsonb_set",
                    "jsonb_replace",
                ] {
                    let e = format!("{f}({d},{p},{v})");
                    script.push_str(&format!("SELECT typeof({e}), hex({e});\n"));
                }
            }
            for f in ["json_remove", "jsonb_remove"] {
                let e = format!("{f}({d},{p})");
                script.push_str(&format!("SELECT typeof({e}), hex({e});\n"));
            }
        }
        for p in [
            "'{\"a\":null}'",
            "'{\"a\":{\"x\":1}}'",
            "'[1]'",
            "'{\"a\":\"xyzw\"}'",
        ] {
            for f in ["json_patch", "jsonb_patch"] {
                let e = format!("{f}({d},{p})");
                script.push_str(&format!("SELECT typeof({e}), hex({e});\n"));
            }
        }
    }
    assert_same("blob-edits", &script);
}
