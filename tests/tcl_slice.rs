//! A curated slice of SQLite's own TCL test suite, run without Tcl.
//!
//! SQLite's `test/*.test` scripts (and `ext/fts5/test`, `ext/rtree`) assert
//! SQL behaviour with `do_execsql_test NAME {SQL} {EXPECTED}`,
//! `do_catchsql_test NAME {SQL} {1 {msg}}`, `do_eqp_test` and `do_test NAME
//! {execsql …} {…}`. The harness under `tests/tcl_slice/` interprets that
//! subset of Tcl (variables, loops, `if`, `expr`, procs, pure list/string
//! commands; Tcl variables in SQL are bound as parameters the way
//! `tclsqlite` binds them), replays each file's statements in order against
//! one connection, and
//! compares results in Tcl list form (`tester.tcl`'s `tcl_precision 15`,
//! NULL as `{}`).
//!
//! * `tcl_slice_corpus` (always runs, CI included) replays the committed,
//!   self-contained corpus `tests/tcl_slice/*.slice`: every case marked
//!   `check` must pass; `fail` cases are known divergences (reported when
//!   they start passing).
//! * `tcl_slice_regenerate` (`--ignored`) rebuilds that corpus from the
//!   SQLite source tree (`reference/sqlite-src-3550000`, or
//!   `$GRAPHITESQL_SQLITE_SRC`) and the pinned `sqlite3` 3.55.0 oracle: each
//!   extracted case runs through both the oracle and graphitesql (the latter
//!   in a worker subprocess, so a crash or hang only costs that case). Cases
//!   where the oracle disagrees with the `.test` expectation are excluded as
//!   environment artifacts (CLI vs. testfixture build options, skipped Tcl,
//!   …). `TCL_SLICE_ONLY=<glob>` limits it to matching file names.

#![cfg(feature = "std")]

#[path = "tcl_slice/engine.rs"]
mod engine;
#[path = "tcl_slice/extract.rs"]
mod extract;
#[path = "tcl_slice/model.rs"]
mod model;
#[path = "tcl_slice/regex.rs"]
mod regex;
#[path = "tcl_slice/tcl.rs"]
mod tcl;
#[path = "tcl_slice/texpr.rs"]
mod texpr;

use engine::{Gsql, Oracle, run_case};
use model::{Case, Outcome, Status, read_corpus, write_corpus};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn corpus_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/tcl_slice")
}

/// The files of the curated slice, as globs relative to the SQLite source
/// tree.
const SLICE: &[&str] = &[
    "test/select[0-9]*.test",
    "test/selectA.test",
    "test/selectB.test",
    "test/selectC.test",
    "test/selectD.test",
    "test/selectE.test",
    "test/selectF.test",
    "test/selectG.test",
    "test/selectH.test",
    "test/expr*.test",
    "test/where*.test",
    "test/join*.test",
    "test/insert*.test",
    "test/update*.test",
    "test/delete*.test",
    "test/trigger*.test",
    "test/view*.test",
    "test/subquery*.test",
    "test/window*.test",
    "test/func*.test",
    "test/date*.test",
    "test/json*.test",
    "test/cast*.test",
    "test/collate*.test",
    "test/between*.test",
    "test/in.test",
    "test/in[0-9]*.test",
    "test/instr*.test",
    "test/intpkey*.test",
    "test/intreal*.test",
    "test/like*.test",
    "test/null*.test",
    "test/orderby*.test",
    "test/limit*.test",
    "test/distinct*.test",
    "test/with*.test",
    "test/upsert*.test",
    "test/returning*.test",
    "test/fkey*.test",
    "test/alter*.test",
    "test/index*.test",
    "test/analyze*.test",
    "test/vacuum*.test",
    "test/pragma*.test",
    "test/autoinc*.test",
    "test/rowid*.test",
    "test/fts3*.test",
    "test/fts4*.test",
    "test/strict*.test",
    "test/types*.test",
    "test/misc*.test",
    "test/printf*.test",
    "test/math*.test",
    "test/coalesce*.test",
    "test/affinity*.test",
    "test/aggnested*.test",
    "test/aggfault*.test",
    "test/agg*.test",
    "test/minmax*.test",
    "test/count*.test",
    "test/check*.test",
    "test/conflict*.test",
    "test/default*.test",
    "test/notnull*.test",
    "test/unique*.test",
    "test/tkt-*.test",
    "test/e_select*.test",
    "test/e_expr*.test",
    "test/e_insert*.test",
    "test/e_update*.test",
    "test/e_delete*.test",
    "test/e_createtable*.test",
    "test/e_droptrigger*.test",
    "test/e_dropview*.test",
    "test/e_reindex*.test",
    "test/e_resolve*.test",
    "test/e_fkey*.test",
    "test/e_vacuum*.test",
    "test/e_totalchanges*.test",
    "test/e_changes*.test",
    "ext/fts5/test/fts5*.test",
    "ext/rtree/rtree*.test",
    "ext/rtree/geopoly*.test",
];

fn slice_name(rel: &str) -> String {
    let base = rel.rsplit('/').next().unwrap().trim_end_matches(".test");
    if rel.starts_with("ext/") {
        let dir = rel.split('/').nth(1).unwrap();
        format!("{dir}-{base}")
    } else {
        base.to_string()
    }
}

fn curated_files(src: &Path) -> Vec<String> {
    let mut out = BTreeSet::new();
    for pat in SLICE {
        let (dir, fpat) = pat.rsplit_once('/').unwrap();
        let Ok(rd) = std::fs::read_dir(src.join(dir)) else {
            continue;
        };
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if tcl::glob_match(fpat, &n) {
                out.insert(format!("{dir}/{n}"));
            }
        }
    }
    out.into_iter().collect()
}

// --- the always-on corpus test ------------------------------------------------

struct CorpusResult {
    file: String,
    checked: usize,
    failures: Vec<String>,
    now_passing: Vec<String>,
}

fn replay(file: &Path) -> CorpusResult {
    let text = std::fs::read_to_string(file).unwrap();
    let cases = read_corpus(&text).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
    let mut g = Gsql::new();
    let mut r = CorpusResult {
        file: file.file_name().unwrap().to_string_lossy().into_owned(),
        checked: 0,
        failures: Vec::new(),
        now_passing: Vec::new(),
    };
    for c in &cases {
        let o = run_case(&mut g, c);
        let ok = c.expect.as_ref().is_some_and(|e| o.matches(e));
        match c.status {
            Status::Check => {
                r.checked += 1;
                if !ok {
                    r.failures.push(describe(&r.file, c, &o));
                }
            }
            Status::Fail if ok => r.now_passing.push(c.name.clone()),
            Status::Fail if std::env::var_os("TCL_SLICE_SHOW_FAIL").is_some() => {
                eprintln!("KNOWNFAIL {}", describe(&r.file, c, &o));
            }
            _ => {}
        }
    }
    r
}

fn describe(file: &str, c: &Case, o: &Outcome) -> String {
    let mut s = format!("{file}: {}\n", c.name);
    for a in &c.actions {
        s.push_str(&format!("    {a:?}\n"));
    }
    s.push_str(&format!(
        "  expected: {:?}\n  got:      {}\n",
        c.expect,
        o.tcl_string()
    ));
    s
}

#[test]
fn tcl_slice_corpus() {
    // The corpus was recorded with the oracle in `TCL_SLICE_TZ`; replay in the
    // same zone by re-running this test in a child process that has it set
    // (setting TZ in-process would need `unsafe` `set_var`).
    if std::env::var("TZ").as_deref() != Ok(TCL_SLICE_TZ) {
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "tcl_slice_corpus",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("TZ", TCL_SLICE_TZ)
            .output()
            .expect("re-run tcl_slice_corpus with TZ pinned");
        print!("{}", String::from_utf8_lossy(&out.stdout));
        eprint!("{}", String::from_utf8_lossy(&out.stderr));
        assert!(
            out.status.success(),
            "tcl_slice_corpus failed (TZ={TCL_SLICE_TZ})"
        );
        return;
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(corpus_dir())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "slice"))
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no corpus files under tests/tcl_slice");
    let jobs = std::thread::available_parallelism()
        .map_or(2, |n| n.get())
        .min(8);
    let queue = std::sync::Mutex::new(files.into_iter());
    let results = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..jobs {
            s.spawn(|| {
                loop {
                    let next = queue.lock().unwrap().next();
                    let Some(f) = next else { break };
                    let r = replay(&f);
                    results.lock().unwrap().push(r);
                }
            });
        }
    });
    let mut results = results.into_inner().unwrap();
    results.sort_by(|a, b| a.file.cmp(&b.file));
    let checked: usize = results.iter().map(|r| r.checked).sum();
    let failures: Vec<&String> = results.iter().flat_map(|r| &r.failures).collect();
    for r in &results {
        if !r.now_passing.is_empty() {
            println!(
                "{}: {} known divergence(s) now pass (regenerate the corpus): {:?}",
                r.file,
                r.now_passing.len(),
                r.now_passing
            );
        }
    }
    println!(
        "tcl_slice: {} files, {checked} checked cases, {} failing",
        results.len(),
        failures.len()
    );
    assert!(
        failures.is_empty(),
        "{} TCL-slice regression(s):\n{}",
        failures.len(),
        failures
            .iter()
            .take(40)
            .map(|s| s.as_str())
            .collect::<String>()
    );
}

// --- extraction statistics ---------------------------------------------------

/// Extraction only (no engines): how many assertions each construct costs.
/// `cargo test --test tcl_slice -- --ignored tcl_slice_extract_stats
/// --nocapture`.
#[test]
#[ignore = "needs the SQLite source tree; prints why assertions are unsupported"]
fn tcl_slice_extract_stats() {
    let Some(src) = sqlite_src() else {
        eprintln!("tcl_slice_extract_stats: SQLite source tree not found; skipping");
        return;
    };
    let only = std::env::var("TCL_SLICE_ONLY").ok();
    let (mut a, mut u, mut cases) = (0, 0, 0);
    let mut reasons: BTreeMap<String, usize> = BTreeMap::new();
    for rel in curated_files(&src) {
        if only
            .as_ref()
            .is_some_and(|g| !tcl::glob_match(g, rel.rsplit('/').next().unwrap()))
        {
            continue;
        }
        let bytes = std::fs::read(src.join(&rel)).unwrap();
        if std::env::var_os("TCL_SLICE_DEBUG").is_some() {
            eprintln!("extracting {rel}");
        }
        let t0 = Instant::now();
        let (c, st) = extract::extract(&String::from_utf8_lossy(&bytes));
        if std::env::var_os("TCL_SLICE_DEBUG").is_some() {
            eprintln!(
                "counts {rel} {} {} {}",
                st.assertions,
                st.unsupported,
                c.iter().filter(|c| c.expect.is_some()).count()
            );
        }
        if t0.elapsed() > Duration::from_millis(500) {
            eprintln!("{rel}: extraction took {:?}", t0.elapsed());
        }
        a += st.assertions;
        u += st.unsupported;
        cases += c.iter().filter(|c| c.expect.is_some()).count();
        for (k, v) in st.reasons {
            *reasons.entry(k).or_default() += v;
        }
    }
    let mut r: Vec<_> = reasons.into_iter().collect();
    r.sort_by_key(|x| std::cmp::Reverse(x.1));
    for (k, v) in r.iter().take(80) {
        println!("{v:6} {k}");
    }
    println!("assertions={a} unsupported={u} extracted={cases}");
}

// --- worker: runs graphitesql over a case list in a subprocess ----------------

#[test]
#[ignore = "subprocess worker for tcl_slice_regenerate"]
fn tcl_slice_worker() {
    let (Ok(inp), Ok(outp)) = (
        std::env::var("TCL_SLICE_WORKER_IN"),
        std::env::var("TCL_SLICE_WORKER_OUT"),
    ) else {
        return;
    };
    std::panic::set_hook(Box::new(|_| {}));
    let cases = read_corpus(&std::fs::read_to_string(inp).unwrap()).unwrap();
    let mut out = std::fs::File::create(outp).unwrap();
    let mut g = Gsql::new();
    for (k, c) in cases.iter().enumerate() {
        writeln!(out, "S {k}").unwrap();
        out.flush().unwrap();
        let o = run_case(&mut g, c);
        writeln!(out, "R {k} {}", o.encode()).unwrap();
        out.flush().unwrap();
    }
}

// --- regeneration -------------------------------------------------------------

fn sqlite_src() -> Option<PathBuf> {
    let p = std::env::var_os("GRAPHITESQL_SQLITE_SRC")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("reference/sqlite-src-3550000")
        });
    p.join("test/tester.tcl").exists().then_some(p)
}

fn oracle_bin() -> Option<PathBuf> {
    let bin = std::env::var_os("GRAPHITESQL_ORACLE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("sqlite3"));
    let out = Command::new(&bin).arg("--version").output().ok()?;
    String::from_utf8_lossy(&out.stdout)
        .starts_with("3.55.0")
        .then_some(bin)
}

fn tmp_root() -> PathBuf {
    let base = std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join(format!("tcl_slice-{}", std::process::id()))
}

#[derive(Default, Clone)]
struct FileReport {
    rel: String,
    assertions: usize,
    unsupported: usize,
    extracted: usize,
    oracle_disagree: usize,
    pass: usize,
    fail: usize,
    omitted: usize,
    note: String,
    failures: Vec<String>,
    excluded: Vec<String>,
}

/// Run `cases` through the graphitesql worker. `Err(Some(k))` names the case
/// it crashed or hung in.
/// The process time zone for both the worker and the `sqlite3` oracle: a POSIX
/// rule (no zoneinfo files needed), non-UTC so `localtime` really shifts.
pub(crate) const TCL_SLICE_TZ: &str = "EST5EDT,M3.2.0,M11.1.0";

fn run_worker(cases: &[Case], work: &Path) -> Result<Vec<Outcome>, Option<usize>> {
    let inp = work.join("worker.in");
    let outp = work.join("worker.out");
    std::fs::write(&inp, write_corpus("", cases)).unwrap();
    let _ = std::fs::remove_file(&outp);
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "tcl_slice_worker",
            "--exact",
            "--ignored",
            "--test-threads=1",
            "--quiet",
        ])
        // Pin the zone: date.test's localtime cases differ between UTC and
        // other zones, so the worker and the oracle must agree on one.
        .env("TZ", TCL_SLICE_TZ)
        .env("TCL_SLICE_WORKER_IN", &inp)
        .env("TCL_SLICE_WORKER_OUT", &outp)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break Some(st);
        }
        if start.elapsed() > Duration::from_secs(180) {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let text = std::fs::read_to_string(&outp).unwrap_or_default();
    let mut outs: BTreeMap<usize, Outcome> = BTreeMap::new();
    let mut last_started = None;
    for line in text.lines() {
        if let Some(k) = line.strip_prefix("S ") {
            last_started = k.parse().ok();
        } else if let Some(rest) = line.strip_prefix("R ") {
            let (k, enc) = rest.split_once(' ').unwrap_or((rest, ""));
            if let (Ok(k), Some(o)) = (k.parse::<usize>(), Outcome::decode(enc)) {
                outs.insert(k, o);
            }
        }
    }
    if outs.len() == cases.len() {
        return Ok(outs.into_values().collect());
    }
    let _ = status;
    Err(last_started)
}

fn process_file(src: &Path, oracle: &Path, rel: &str) -> (FileReport, Vec<Case>) {
    let mut rep = FileReport {
        rel: rel.to_string(),
        ..Default::default()
    };
    let bytes = std::fs::read(src.join(rel)).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    let (cases, stats) = extract::extract(&text);
    rep.assertions = stats.assertions;
    rep.unsupported = stats.unsupported;
    let work = tmp_root().join(slice_name(rel));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).unwrap();
    let mut omit: BTreeSet<usize> = BTreeSet::new();
    let mut result = Vec::new();
    for _attempt in 0..8 {
        let active: Vec<(usize, &Case)> = cases
            .iter()
            .enumerate()
            .filter(|(k, _)| !omit.contains(k))
            .collect();
        // The oracle.
        let odir = work.join("oracle");
        let _ = std::fs::remove_dir_all(&odir);
        std::fs::create_dir_all(&odir).unwrap();
        let mut o = Oracle::new(oracle, &odir);
        let mut oracle_out = Vec::new();
        let mut culprit = None;
        for (k, c) in &active {
            let r = run_case(&mut o, c);
            if o.timed_out {
                culprit = Some(*k);
                break;
            }
            oracle_out.push(r);
        }
        drop(o);
        if let Some(k) = culprit {
            rep.note
                .push_str(&format!("[oracle timeout in {}] ", cases[k].name));
            omit.insert(k);
            continue;
        }
        // graphitesql, in a worker.
        let list: Vec<Case> = active.iter().map(|(_, c)| (*c).clone()).collect();
        let gsql_out = match run_worker(&list, &work) {
            Ok(v) => v,
            Err(Some(pos)) => {
                rep.note.push_str(&format!(
                    "[graphitesql crash/hang in {}] ",
                    active[pos].1.name
                ));
                omit.insert(active[pos].0);
                continue;
            }
            Err(None) => {
                rep.note = "worker failed to start".into();
                break;
            }
        };
        // Classify.
        result.clear();
        let (mut pass, mut fail, mut dis, mut ext) = (0, 0, 0, 0);
        rep.failures.clear();
        rep.excluded.clear();
        for (i, (_, c)) in active.iter().enumerate() {
            let mut c = (*c).clone();
            c.status = Status::Run;
            if let Some(e) = &c.expect {
                ext += 1;
                if oracle_out[i].matches(e) {
                    // Keep the corpus small: a large expectation the oracle
                    // reproduces exactly is stored as a digest.
                    if let model::Expect::List(raw) = e
                        && raw.len() > 256
                        && oracle_out[i].equals_exactly(raw)
                    {
                        c.expect = Some(model::Expect::Hash(oracle_out[i].digest()));
                    }
                    if gsql_out[i].matches(c.expect.as_ref().unwrap()) {
                        c.status = Status::Check;
                        pass += 1;
                    } else {
                        c.status = Status::Fail;
                        fail += 1;
                        rep.failures.push(describe(rel, &c, &gsql_out[i]));
                    }
                } else {
                    dis += 1;
                    rep.excluded.push(describe(rel, &c, &oracle_out[i]));
                }
            }
            result.push(c);
        }
        rep.extracted = ext;
        rep.pass = pass;
        rep.fail = fail;
        rep.oracle_disagree = dis;
        rep.omitted = omit.len();
        break;
    }
    let _ = std::fs::remove_dir_all(&work);
    // Only what leads up to the last checked (or known-failing) case matters.
    if let Some(last) = result.iter().rposition(|c| c.status != Status::Run) {
        result.truncate(last + 1);
    } else {
        result.clear();
    }
    (rep, result)
}

#[test]
#[ignore = "regenerates tests/tcl_slice from the SQLite source tree + sqlite3 oracle"]
fn tcl_slice_regenerate() {
    let Some(src) = sqlite_src() else {
        eprintln!("tcl_slice_regenerate: SQLite source tree not found; skipping");
        return;
    };
    let Some(oracle) = oracle_bin() else {
        eprintln!("tcl_slice_regenerate: sqlite3 3.55.0 oracle not found; skipping");
        return;
    };
    let only = std::env::var("TCL_SLICE_ONLY").ok();
    let files: Vec<String> = curated_files(&src)
        .into_iter()
        .filter(|f| {
            only.as_ref()
                .is_none_or(|g| tcl::glob_match(g, f.rsplit('/').next().unwrap()))
        })
        .collect();
    let jobs: usize = std::env::var("TCL_SLICE_JOBS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(4);
    let queue = std::sync::Mutex::new(files.clone().into_iter());
    let reports = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..jobs {
            s.spawn(|| {
                loop {
                    let next = queue.lock().unwrap().next();
                    let Some(rel) = next else { break };
                    let (rep, cases) = process_file(&src, &oracle, &rel);
                    let name = slice_name(&rel);
                    let path = corpus_dir().join(format!("{name}.slice"));
                    if rep.pass > 0 {
                        let header = format!(
                            "Extracted from SQLite 3.55.0 {rel} (public domain: SQLite's test\n\
                             suite carries no copyright; see https://sqlite.org/copyright.html).\n\
                             Generated by tests/tcl_slice.rs `tcl_slice_regenerate`; every `check`\n\
                             expectation was verified against the sqlite3 3.55.0 CLI.\n\
                             {} assertions, {} unsupported, {} oracle-excluded, {} check, {} known divergences.",
                            rep.assertions, rep.unsupported, rep.oracle_disagree, rep.pass, rep.fail
                        );
                        std::fs::write(&path, write_corpus(&header, &cases)).unwrap();
                    } else {
                        let _ = std::fs::remove_file(&path);
                    }
                    eprintln!(
                        "{rel}: {} pass / {} fail ({} excluded, {} unsupported) {}",
                        rep.pass, rep.fail, rep.oracle_disagree, rep.unsupported, rep.note
                    );
                    reports.lock().unwrap().push(rep);
                }
            });
        }
    });
    let mut reports = reports.into_inner().unwrap();
    reports.sort_by(|a, b| a.rel.cmp(&b.rel));
    let mut summary = String::new();
    let mut fails = String::new();
    let mut excluded = String::new();
    let (mut ta, mut tu, mut te, mut td, mut tp, mut tf) = (0, 0, 0, 0, 0, 0);
    summary.push_str(
        "file assertions unsupported extracted oracle_excluded pass fail omitted pass_rate\n",
    );
    for r in &reports {
        let rate = if r.pass + r.fail > 0 {
            100.0 * r.pass as f64 / (r.pass + r.fail) as f64
        } else {
            0.0
        };
        summary.push_str(&format!(
            "{} {} {} {} {} {} {} {} {rate:.1}%\n",
            r.rel,
            r.assertions,
            r.unsupported,
            r.extracted,
            r.oracle_disagree,
            r.pass,
            r.fail,
            r.omitted
        ));
        ta += r.assertions;
        tu += r.unsupported;
        te += r.extracted;
        td += r.oracle_disagree;
        tp += r.pass;
        tf += r.fail;
        for f in &r.failures {
            fails.push_str(f);
        }
        for f in &r.excluded {
            excluded.push_str(f);
        }
    }
    summary.push_str(&format!(
        "TOTAL files={} assertions={ta} unsupported={tu} extracted={te} oracle_excluded={td} pass={tp} fail={tf}\n",
        reports.len()
    ));
    let out_dir = std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    std::fs::write(out_dir.join("tcl_slice_summary.txt"), &summary).unwrap();
    if only.is_none() {
        // The per-file pass rates, committed next to the corpus.
        std::fs::write(corpus_dir().join("summary.txt"), &summary).unwrap();
    }
    std::fs::write(out_dir.join("tcl_slice_failures.txt"), &fails).unwrap();
    std::fs::write(out_dir.join("tcl_slice_excluded.txt"), &excluded).unwrap();
    println!("{summary}");
}
