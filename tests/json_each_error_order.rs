//! `json_each` / `json_tree` check their arguments in `jsonEachFilter`'s
//! order: the document first (a non-JSONB value that does not parse is
//! `malformed JSON`), then the ROOT path. Checked against the `sqlite3`
//! oracle through both shells (stdout and stderr byte for byte).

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

/// Every pairing of a bad / NULL / JSONB / text document with a bad /
/// NULL / valid / missing path, for each of the four table functions.
#[test]
fn json_each_document_before_path() {
    let docs = [
        "'{x'",
        "''",
        "NULL",
        "1",
        "'[1,{\"a\":2}]'",
        "x'13'",
        "x'ff'",
        "x'00'",
        "x'4a'",
        "x''",
        "x'5b315d'",
        "x'cc'",
        "x'3b1301'",
        "x'1301'",
        "x'2b1301'",
        "x'4c17611301'",
        "jsonb('[1,2]')",
        "x'7b7d'",
        "x'3c1761'",
    ];
    let paths = [
        None,
        Some("'x'"),
        Some("NULL"),
        Some("'$'"),
        Some("'$.a['"),
        Some("'$[0]'"),
        Some("1"),
        Some("x'24'"),
        Some("'$.a'"),
        Some("''"),
    ];
    let mut script = String::new();
    for f in ["json_each", "json_tree", "jsonb_each", "jsonb_tree"] {
        for d in docs {
            for p in paths {
                let args = match p {
                    None => d.to_string(),
                    Some(p) => format!("{d}, {p}"),
                };
                script.push_str(&format!(
                    "SELECT count(*), group_concat(fullkey) FROM {f}({args});\n"
                ));
            }
        }
    }
    assert_same("json-each-arg-order", &script);
}
