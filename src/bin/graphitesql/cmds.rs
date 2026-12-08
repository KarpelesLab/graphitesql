//! Dot-command name resolution (abbreviations, in `do_meta_command`'s order)
//! and the dot-commands implemented outside the core dispatcher.

use super::ext::{self, show_help};
use super::*;

/// How a dot-command name may be abbreviated.
#[derive(Clone, Copy)]
enum Abbrev {
    /// Any prefix of at least N bytes.
    Min(usize),
    /// Only the full name.
    Exact,
}

/// Every dot-command, in the order `do_meta_command` tests them, with the
/// abbreviation rule that test applies. The first match wins.
const COMMANDS: &[(&str, Abbrev)] = &[
    ("auth", Abbrev::Min(1)),
    ("archive", Abbrev::Min(1)),
    ("backup", Abbrev::Min(3)),
    ("save", Abbrev::Min(3)),
    ("bail", Abbrev::Min(3)),
    ("binary", Abbrev::Min(3)),
    ("breakpoint", Abbrev::Min(3)),
    ("cd", Abbrev::Exact),
    ("changes", Abbrev::Min(3)),
    ("check", Abbrev::Min(3)),
    ("clone", Abbrev::Min(1)),
    ("connection", Abbrev::Min(1)),
    ("crlf", Abbrev::Exact),
    ("crnl", Abbrev::Exact),
    ("databases", Abbrev::Min(2)),
    ("dbconfig", Abbrev::Min(3)),
    ("dbinfo", Abbrev::Min(3)),
    ("dbtotxt", Abbrev::Min(3)),
    ("diskused", Abbrev::Exact),
    ("dump", Abbrev::Min(1)),
    ("echo", Abbrev::Min(1)),
    ("elseif", Abbrev::Exact),
    ("else", Abbrev::Exact),
    ("endif", Abbrev::Exact),
    ("eqp", Abbrev::Min(1)),
    ("exit", Abbrev::Min(1)),
    ("explain", Abbrev::Min(1)),
    ("expert", Abbrev::Min(1)),
    ("filectrl", Abbrev::Min(1)),
    ("fullschema", Abbrev::Min(1)),
    ("headers", Abbrev::Min(1)),
    ("help", Abbrev::Min(1)),
    ("if", Abbrev::Exact),
    ("import", Abbrev::Min(1)),
    ("imposter", Abbrev::Min(1)),
    ("indices", Abbrev::Min(1)),
    ("indexes", Abbrev::Min(1)),
    ("intck", Abbrev::Min(1)),
    ("iotrace", Abbrev::Min(1)),
    ("limits", Abbrev::Min(5)),
    ("lint", Abbrev::Min(3)),
    ("load", Abbrev::Min(1)),
    ("log", Abbrev::Min(1)),
    ("mode", Abbrev::Min(1)),
    ("nonce", Abbrev::Exact),
    ("nullvalue", Abbrev::Min(1)),
    ("open", Abbrev::Min(2)),
    ("output", Abbrev::Min(1)),
    ("once", Abbrev::Min(1)),
    ("excel", Abbrev::Exact),
    ("www", Abbrev::Exact),
    ("parameter", Abbrev::Min(3)),
    ("print", Abbrev::Min(3)),
    ("progress", Abbrev::Min(3)),
    ("prompt", Abbrev::Min(1)),
    ("quit", Abbrev::Min(1)),
    ("read", Abbrev::Exact),
    ("recover", Abbrev::Min(1)),
    ("restore", Abbrev::Min(3)),
    ("safe", Abbrev::Exact),
    ("scanstats", Abbrev::Min(1)),
    ("scanstatus", Abbrev::Min(1)),
    ("schema", Abbrev::Min(1)),
    ("session", Abbrev::Min(3)),
    ("selftest", Abbrev::Min(4)),
    ("separator", Abbrev::Min(1)),
    ("sha3sum", Abbrev::Min(4)),
    ("shell", Abbrev::Min(1)),
    ("system", Abbrev::Min(1)),
    ("show", Abbrev::Min(1)),
    ("stats", Abbrev::Min(1)),
    ("tables", Abbrev::Min(2)),
    ("testcase", Abbrev::Exact),
    ("testctrl", Abbrev::Min(8)),
    ("timeout", Abbrev::Min(5)),
    ("timer", Abbrev::Min(5)),
    ("trace", Abbrev::Min(1)),
    ("unmodule", Abbrev::Min(1)),
    ("version", Abbrev::Min(1)),
    ("vfsinfo", Abbrev::Min(1)),
    ("vfslist", Abbrev::Min(1)),
    ("vfsname", Abbrev::Min(1)),
    ("wheretrace", Abbrev::Min(1)),
    ("width", Abbrev::Min(1)),
];

/// The full dot-command name `typed` resolves to, if any.
pub fn resolve(typed: &str) -> Option<&'static str> {
    let n = typed.len();
    if n == 0 {
        return None;
    }
    // `.oX` abbreviations hit `.open` (n >= 2) before `.output`/`.once`.
    COMMANDS.iter().find_map(|(full, ab)| {
        let ok = match ab {
            Abbrev::Min(m) => n >= *m && full.starts_with(typed),
            Abbrev::Exact => *full == typed,
        };
        ok.then_some(*full)
    })
}

/// Commands that run without opening the database (no `open_db` call).
pub fn needs_db(full: &str) -> bool {
    !matches!(
        full,
        "bail"
            | "binary"
            | "breakpoint"
            | "cd"
            | "changes"
            | "check"
            | "crlf"
            | "crnl"
            | "echo"
            | "elseif"
            | "else"
            | "endif"
            | "eqp"
            | "exit"
            | "explain"
            | "headers"
            | "help"
            | "if"
            | "log"
            | "mode"
            | "nonce"
            | "nullvalue"
            | "open"
            | "output"
            | "once"
            | "excel"
            | "www"
            | "print"
            | "progress"
            | "prompt"
            | "quit"
            | "read"
            | "safe"
            | "separator"
            | "shell"
            | "system"
            | "show"
            | "stats"
            | "testcase"
            | "timer"
            | "trace"
            | "version"
            | "vfsinfo"
            | "vfslist"
            | "vfsname"
            | "width"
    )
}

/// `aLimit[]`: name and the default value graphitesql reports.
const LIMITS: [(&str, i64); 16] = [
    ("length", 1_000_000_000),
    ("sql_length", 1_000_000_000),
    ("column", 2000),
    ("expr_depth", 1000),
    ("parser_depth", 2500),
    ("compound_select", 500),
    ("vdbe_op", 250_000_000),
    ("function_arg", 1000),
    ("attached", 10),
    ("like_pattern_length", 50000),
    ("variable_number", 32766),
    ("trigger_depth", 1000),
    ("worker_threads", 0),
    ("schema", 10_000_000),
    ("trigger_steps", 65000),
    ("ctes", 50000),
];

/// `aDbConfig[]` names with their defaults.
const DBCONFIG: [(&str, bool); 21] = [
    ("attach_create", true),
    ("attach_write", true),
    ("comments", true),
    ("defensive", true),
    ("dqs_ddl", false),
    ("dqs_dml", false),
    ("enable_fkey", false),
    ("enable_qpsg", false),
    ("enable_trigger", true),
    ("enable_view", true),
    ("fts3_tokenizer", false),
    ("legacy_alter_table", false),
    ("legacy_file_format", false),
    ("load_extension", true),
    ("no_ckpt_on_close", false),
    ("reset_database", false),
    ("reverse_scanorder", false),
    ("stmt_scanstatus", false),
    ("trigger_eqp", false),
    ("trusted_schema", false),
    ("writable_schema", false),
];

fn first_text(conn: &Connection, sql: &str) -> Option<String> {
    let r = conn.query(sql).ok()?;
    r.rows.first().map(|row| text_of(row.first()))
}

fn first_int(conn: &Connection, sql: &str) -> i64 {
    first_text(conn, sql)
        .and_then(|s| leading_int(&s))
        .unwrap_or(0)
}

impl Shell {
    /// Dot-commands implemented here. `None` passes `full` on to the core
    /// dispatcher; `Some(-1)` means "`.nonce` accepted".
    pub(crate) fn dot_cmd_ext(
        &mut self,
        conn: &mut Connection,
        full: &str,
        args: &[String],
    ) -> Option<i32> {
        let n_arg = args.len();
        let rc = match full {
            "help" => self.dot_cmd_help(args),
            "open" => self.dot_cmd_open(conn, args),
            "parameter" => {
                if n_arg <= 1 {
                    let (h, _) = show_help(Some("parameter"));
                    let _ = self.out.write_all(h.as_bytes());
                    1
                } else {
                    self.dot_cmd_parameter(conn, args)
                }
            }
            "eqp" => self.dot_cmd_eqp(args),
            "timer" => self.dot_cmd_timer(args),
            "explain" => {
                if n_arg >= 2 {
                    self.mode.auto_explain = args[1] == "auto" || boolean_value(&args[1]);
                }
                0
            }
            "nonce" => {
                if n_arg != 2 {
                    eprintln!("Usage: .nonce NONCE");
                    1
                } else if self.nonce.as_deref() != Some(args[1].as_str()) {
                    eprintln!("line {}: incorrect nonce: \"{}\"", self.lineno, args[1]);
                    std::process::exit(1);
                } else {
                    self.safe_mode = false;
                    return Some(-1);
                }
            }
            "cd" => {
                self.fail_if_safe_mode("cannot run .cd in safe mode");
                if n_arg == 2 {
                    if std::env::set_current_dir(&args[1]).is_err() {
                        eprintln!("Cannot change to directory \"{}\"", args[1]);
                        1
                    } else {
                        0
                    }
                } else {
                    eprintln!("Usage: .cd DIRECTORY");
                    1
                }
            }
            "crlf" | "crnl" => {
                if n_arg == 2 {
                    self.crlf = false;
                }
                eprintln!("crlf is {}", if self.crlf { "ON" } else { "OFF" });
                0
            }
            "shell" | "system" => {
                self.fail_if_safe_mode(&format!("cannot run .{} in safe mode", args[0]));
                if n_arg < 2 {
                    eprintln!("Usage: .system COMMAND");
                    return Some(1);
                }
                let mut cmd = String::new();
                for (i, a) in args[1..].iter().enumerate() {
                    if i > 0 {
                        cmd.push(' ');
                    }
                    if a.contains(' ') {
                        cmd.push_str(&format!("\"{a}\""));
                    } else {
                        cmd.push_str(a);
                    }
                }
                let _ = self.out.flush();
                let st = std::process::Command::new("/bin/sh")
                    .arg("-c")
                    .arg(&cmd)
                    .status();
                let x = match st {
                    Ok(s) => s.code().map(|c| c << 8).unwrap_or(1),
                    Err(_) => 127 << 8,
                };
                if x != 0 {
                    eprintln!("System command returns {x}");
                }
                0
            }
            "timeout" => 0,
            "diskused" => self.dot_cmd_diskused_ext(conn, args),
            "databases" => self.dot_cmd_databases(conn),
            "dbinfo" => self.dot_cmd_dbinfo(conn, args),
            "dbtotxt" => self.dot_cmd_dbtotxt(conn),
            "dbconfig" => self.dot_cmd_dbconfig(args),
            "limits" => self.dot_cmd_limits(args),
            "lint" => self.dot_cmd_lint(conn, args),
            "sha3sum" => self.dot_cmd_sha3sum(conn, args),
            "stats" => self.dot_cmd_stats(args),
            "scanstats" | "scanstatus" => {
                if n_arg == 2 {
                    self.scanstats = match args[1].as_str() {
                        "vm" => 3,
                        "est" => 2,
                        z => boolean_value(z) as u8,
                    };
                    0
                } else {
                    eprintln!("Usage: .scanstats on|off|est");
                    1
                }
            }
            "vfsinfo" | "vfslist" | "vfsname" => {
                let (name, ver, sz, mx) = ("unix", 3, 120, 512);
                let info = |cur: &str| {
                    format!(
                        "vfs.zName      = \"{name}\"{cur}\nvfs.iVersion   = {ver}\nvfs.szOsFile   = {sz}\nvfs.mxPathname = {mx}\n"
                    )
                };
                let s = match full {
                    "vfsinfo" => info(""),
                    "vfslist" => {
                        let mut s = info("  <--- CURRENT");
                        for (n, v, z, m) in [
                            ("apndvfs", 3, 144, 1024),
                            ("memdb", 2, 120, 1024),
                            ("unix-excl", 3, 120, 512),
                            ("unix-dotfile", 3, 120, 512),
                            ("unix-none", 3, 120, 512),
                        ] {
                            s.push_str(&format!(
                                "-----------------------------------\nvfs.zName      = \"{n}\"\nvfs.iVersion   = {v}\nvfs.szOsFile   = {z}\nvfs.mxPathname = {m}\n"
                            ));
                        }
                        s
                    }
                    _ => format!("{name}\n"),
                };
                let _ = self.out.write_all(s.as_bytes());
                0
            }
            "restore" => self.dot_cmd_restore(conn, args),
            "clone" => {
                self.fail_if_safe_mode("cannot run .clone in safe mode");
                if n_arg != 2 {
                    self.dot_cmd_error(Some(n_arg), None, Some("missing FILE argument"));
                    1
                } else {
                    let sql = format!("VACUUM INTO '{}'", args[1].replace('\'', "''"));
                    match conn.execute(&sql) {
                        Ok(_) => 0,
                        Err(e) => {
                            eprintln!("Error: {}", raw_error_message(&e));
                            1
                        }
                    }
                }
            }
            "log" => {
                if n_arg != 2 {
                    eprintln!("Usage: .log FILENAME");
                    1
                } else {
                    let mut z = args[1].as_str();
                    if self.safe_mode && z != "on" && z != "off" {
                        println!("cannot set .log to anything other than \"on\" or \"off\"");
                        z = "off";
                    }
                    if z == "on" {
                        z = "stdout";
                    }
                    self.log = (z != "off").then(|| z.to_string());
                    0
                }
            }
            "binary" => {
                if n_arg != 2 {
                    eprintln!("Usage: .binary on|off");
                    1
                } else {
                    0
                }
            }
            "breakpoint" | "progress" | "wheretrace" | "iotrace" => 0,
            "recover" => self.dot_cmd_recover(conn, args),
            "excel" | "www" => {
                eprintln!(
                    "Error: .{full} is not supported by graphitesql (no system browser/spreadsheet hook)"
                );
                1
            }
            "archive" | "load" | "expert" | "imposter" | "session" | "filectrl" | "intck"
            | "selftest" | "testctrl" | "unmodule" | "connection" | "auth" | "fullschema"
            | "trace" => {
                if matches!(full, "archive" | "load") {
                    self.fail_if_safe_mode(&format!("cannot run .{} in safe mode", args[0]));
                }
                return self.dot_cmd_more(conn, full, args);
            }
            _ => return None,
        };
        Some(rc)
    }

    /// Commands that are recognized but only partially (or not) supported.
    fn dot_cmd_more(&mut self, conn: &mut Connection, full: &str, args: &[String]) -> Option<i32> {
        let rc = match full {
            "fullschema" => self.dot_cmd_fullschema(conn, args),
            "testctrl" => {
                // The informational subset: no test-control hooks exist here.
                if args.len() < 2 {
                    eprintln!("Usage: .testctrl CMD ...\nAvailable commands: (none)");
                    1
                } else {
                    eprintln!(
                        "Error: unknown test-control: {}\nUse \".testctrl --help\" for help",
                        args[1]
                    );
                    1
                }
            }
            "load" if args.len() < 2 || args[1].is_empty() => {
                eprintln!("Usage: .load FILE ?ENTRYPOINT?");
                1
            }
            "load" => {
                eprintln!(
                    "Error: {}: loadable extensions are not supported by graphitesql",
                    args[1]
                );
                1
            }
            _ => {
                eprintln!("Error: .{full} is not supported by graphitesql");
                1
            }
        };
        Some(rc)
    }

    /// `.diskused ?SCHEMA?`.
    fn dot_cmd_diskused_ext(&mut self, conn: &mut Connection, args: &[String]) -> i32 {
        let mut schema: Option<&str> = None;
        for (ii, z) in args.iter().enumerate().skip(1) {
            if z.starts_with('-') {
                self.dot_cmd_error(Some(ii), Some("unknown option"), None);
                return 1;
            }
            if schema.is_some() {
                self.dot_cmd_error(Some(ii), Some("unknown argument"), None);
                return 1;
            }
            schema = Some(z);
        }
        let sql = match schema {
            Some(s) => format!("SELECT diskused('{}')", s.replace('\'', "''")),
            None => String::from("SELECT diskused(NULL)"),
        };
        let saved = self.mode.clone();
        self.mode_change(MODE_BATCH);
        let r = self.shell_exec(conn, &sql);
        self.mode = saved;
        if let Err((ty, tail)) = r {
            eprintln!("{ty}: {tail}");
        }
        0
    }

    /// `.databases`.
    fn dot_cmd_databases(&mut self, conn: &Connection) -> i32 {
        let Ok(r) = conn.query("PRAGMA database_list") else {
            return 1;
        };
        let mut buf = String::new();
        for row in &r.rows {
            let name = text_of(row.get(1));
            let file = full_path(&text_of(row.get(2)));
            let ro = self.open.readonly && name == "main";
            let txn = if name == "main" && !conn.is_autocommit() {
                " write-txn"
            } else {
                ""
            };
            buf.push_str(&format!(
                "{name}: {} {}{txn}\n",
                if file.is_empty() { "\"\"" } else { &file },
                if ro { "r/o" } else { "r/w" }
            ));
        }
        let _ = self.out.write_all(buf.as_bytes());
        0
    }

    /// `.dbinfo ?DB?`.
    fn dot_cmd_dbinfo(&mut self, conn: &Connection, args: &[String]) -> i32 {
        let db = args.get(1).map(String::as_str).unwrap_or("main");
        let hdr = if db.eq_ignore_ascii_case("main") {
            conn.query("SELECT data FROM sqlite_dbpage WHERE pgno=1")
                .ok()
                .and_then(|r| match r.rows.first().and_then(|x| x.first()) {
                    Some(Value::Blob(b)) if b.len() > 100 => Some(b[..100].to_vec()),
                    _ => None,
                })
        } else {
            None
        };
        let Some(h) = hdr else {
            eprintln!("unable to read database header");
            return 1;
        };
        let g2 = |o: usize| u16::from_be_bytes([h[o], h[o + 1]]) as u32;
        let g4 = |o: usize| u32::from_be_bytes([h[o], h[o + 1], h[o + 2], h[o + 3]]);
        let mut out = String::new();
        let mut pgsz = g2(16);
        if pgsz == 1 {
            pgsz = 65536;
        }
        out.push_str(&format!("{:<20} {}\n", "database page size:", pgsz));
        out.push_str(&format!("{:<20} {}\n", "write format:", h[18]));
        out.push_str(&format!("{:<20} {}\n", "read format:", h[19]));
        out.push_str(&format!("{:<20} {}\n", "reserved bytes:", h[20]));
        for (name, ofst) in [
            ("file change counter:", 24),
            ("database page count:", 28),
            ("freelist page count:", 36),
            ("schema cookie:", 40),
            ("schema format:", 44),
            ("default cache size:", 48),
            ("autovacuum top root:", 52),
            ("incremental vacuum:", 64),
            ("text encoding:", 56),
            ("user version:", 60),
            ("application id:", 68),
            ("software version:", 96),
        ] {
            let v = g4(ofst);
            out.push_str(&format!("{name:<20} {v}"));
            if ofst == 56 {
                out.push_str(match v {
                    1 => " (utf8)",
                    2 => " (utf16le)",
                    3 => " (utf16be)",
                    _ => "",
                });
            }
            out.push('\n');
        }
        let tab = if db == "temp" {
            String::from("sqlite_temp_schema")
        } else {
            format!("\"{}\".sqlite_schema", db.replace('"', "\"\""))
        };
        for (name, q) in [
            (
                "number of tables:",
                "SELECT count(*) FROM %s WHERE type='table'",
            ),
            (
                "number of indexes:",
                "SELECT count(*) FROM %s WHERE type='index'",
            ),
            (
                "number of triggers:",
                "SELECT count(*) FROM %s WHERE type='trigger'",
            ),
            (
                "number of views:",
                "SELECT count(*) FROM %s WHERE type='view'",
            ),
            ("schema size:", "SELECT total(length(sql)) FROM %s"),
        ] {
            let v = first_int(conn, &q.replace("%s", &tab));
            out.push_str(&format!("{name:<20} {v}\n"));
        }
        out.push_str(&format!("{:<20} {}\n", "data version", 1));
        let _ = self.out.write_all(out.as_bytes());
        0
    }

    /// `.dbtotxt`.
    fn dot_cmd_dbtotxt(&mut self, conn: &Connection) -> i32 {
        let pgsz = first_int(conn, "PRAGMA page_size");
        let n_page = first_int(conn, "PRAGMA page_count");
        if !(512..=65536).contains(&pgsz) || (pgsz & (pgsz - 1)) != 0 || n_page < 1 {
            return 1;
        }
        let file = conn
            .query("PRAGMA database_list")
            .ok()
            .and_then(|r| r.rows.first().map(|row| text_of(row.get(2))))
            .unwrap_or_default();
        let file = if file.is_empty() {
            "unk.db".to_string()
        } else {
            file
        };
        let tail = match file.rfind('/') {
            Some(p) if p + 1 < file.len() => file[p + 1..].to_string(),
            Some(p) => file[p..].to_string(),
            None => file,
        };
        let mut out = format!("| size {} pagesize {pgsz} filename {tail}\n", n_page * pgsz);
        let Ok(r) = conn.query("SELECT pgno, data FROM sqlite_dbpage ORDER BY pgno") else {
            return 1;
        };
        let show = |c: u8| -> char {
            if (b' '..=b'~').contains(&c) && !matches!(c, b'{' | b'}' | b'"' | b'\\') {
                c as char
            } else {
                '.'
            }
        };
        for row in &r.rows {
            let pgno = match row.first() {
                Some(Value::Integer(i)) => *i,
                _ => continue,
            };
            let Some(Value::Blob(data)) = row.get(1) else {
                continue;
            };
            let mut seen = false;
            for (i, line) in data.chunks(16).enumerate().take(pgsz as usize / 16) {
                if line.iter().all(|&b| b == 0) {
                    continue;
                }
                if !seen {
                    out.push_str(&format!("| page {pgno} offset {}\n", (pgno - 1) * pgsz));
                    seen = true;
                }
                out.push_str(&format!("|  {:5}:", i * 16));
                for b in line {
                    out.push_str(&format!(" {b:02x}"));
                }
                out.push_str("   ");
                for &b in line {
                    out.push(show(b));
                }
                out.push('\n');
            }
        }
        out.push_str(&format!("| end {tail}\n"));
        let _ = self.out.write_all(out.as_bytes());
        0
    }

    /// `.dbconfig ?op? ?val?` (settings are reported, not enforced).
    fn dot_cmd_dbconfig(&mut self, args: &[String]) -> i32 {
        let mut out = String::new();
        let mut found = false;
        for (name, dflt) in DBCONFIG {
            if args.len() > 1 && args[1] != name {
                continue;
            }
            let key = name.to_string();
            if args.len() >= 3 {
                let v = boolean_value(&args[2]);
                match self.dbconfig.iter_mut().find(|(k, _)| *k == key) {
                    Some(e) => e.1 = v,
                    None => self.dbconfig.push((key.clone(), v)),
                }
            }
            let mut v = self
                .dbconfig
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| *v)
                .unwrap_or(dflt);
            if args.len() < 3
                && self.testing_mode
                && matches!(name, "defensive" | "trusted_schema")
                && !self.dbconfig.iter().any(|(k, _)| *k == key)
            {
                v = !dflt;
            }
            out.push_str(&format!("{name:>19} {}\n", if v { "on" } else { "off" }));
            found = true;
            if args.len() > 1 {
                break;
            }
        }
        let _ = self.out.write_all(out.as_bytes());
        if args.len() > 1 && !found {
            self.dot_cmd_error(
                Some(1),
                Some("unknown dbconfig"),
                Some("Enter \".dbconfig\" with no arguments for a list"),
            );
            return 1;
        }
        0
    }

    /// `.limits ?NAME? ?VALUE?` (values are recorded and reported).
    fn dot_cmd_limits(&mut self, args: &[String]) -> i32 {
        let get = |sh: &Shell, i: usize| -> i64 {
            sh.limits
                .iter()
                .find(|(k, _)| *k == i)
                .map(|(_, v)| *v)
                .unwrap_or(LIMITS[i].1)
        };
        if args.len() == 1 {
            for (i, (name, _)) in LIMITS.iter().enumerate() {
                println!("{name:>20} {}", get(self, i));
            }
            return 0;
        }
        if args.len() > 3 {
            eprintln!("Usage: .limit NAME ?NEW-VALUE?");
            return 1;
        }
        let a = &args[1];
        let mut hit: Option<usize> = None;
        for (i, (name, _)) in LIMITS.iter().enumerate() {
            if name.len() >= a.len() && name[..a.len()].eq_ignore_ascii_case(a) {
                if hit.is_some() {
                    eprintln!("ambiguous limit: \"{a}\"");
                    return 1;
                }
                hit = Some(i);
            }
        }
        let Some(i) = hit else {
            eprintln!("unknown limit: \"{a}\"\nenter \".limits\" with no arguments for a list.");
            return 1;
        };
        if args.len() == 3 {
            let v = integer_value(&args[2]) as i32 as i64;
            if v >= 0 {
                let v = v.min(LIMITS[i].1.max(1));
                match self.limits.iter_mut().find(|(k, _)| *k == i) {
                    Some(e) => e.1 = v,
                    None => self.limits.push((i, v)),
                }
            }
        } else {
            println!("{:>20} {}", LIMITS[i].0, get(self, i));
        }
        0
    }

    /// `.lint fkey-indexes ?-verbose? ?-groupbyparent?`.
    fn dot_cmd_lint(&mut self, conn: &mut Connection, args: &[String]) -> i32 {
        let n = args.get(1).map_or(0, |a| a.len());
        if n < 1
            || !"fkey-indexes"[..n.min(12)].eq_ignore_ascii_case(&args[1][..n.min(12)])
            || n > 12
        {
            eprintln!("Usage {} sub-command ?switches...?", args[0]);
            eprintln!("Where sub-commands are:");
            eprintln!("    fkey-indexes");
            return 0;
        }
        let mut verbose = false;
        let mut group = false;
        for a in &args[2..] {
            let m = a.len();
            if m > 1 && m <= 8 && "-verbose"[..m].eq_ignore_ascii_case(a) {
                verbose = true;
            } else if m > 1 && m <= 14 && "-groupbyparent"[..m].eq_ignore_ascii_case(a) {
                group = true;
            } else {
                eprintln!("Usage: {} {} ?-verbose? ?-groupbyparent?", args[0], args[1]);
                return 0;
            }
        }
        let indent = if group { "    " } else { "" };
        conn.register_function("fkey_collate_clause", |a| {
            if a.len() != 4 {
                return Err(graphitesql::Error::Error(
                    "wrong number of arguments to function fkey_collate_clause()".into(),
                ));
            }
            Ok(Value::Text("".into()))
        });
        let sql = format!(
            "SELECT \
     'EXPLAIN QUERY PLAN SELECT 1 FROM ' || {qn} || ' WHERE ' \
  || group_concat({qn} || '.' || {qf} || '=?' \
  || fkey_collate_clause(f.[table], COALESCE(f.[to], p.[name]), s.name, f.[from]),' AND '), \
     'SEARCH ' || s.name || ' USING COVERING INDEX*(' || group_concat('*=?', ' AND ') || ')', \
     s.name  || '(' || group_concat(f.[from],  ', ') || ')', \
     f.[table] || '(' || group_concat(COALESCE(f.[to], p.[name])) || ')', \
     'CREATE INDEX ' || quote(s.name ||'_'|| group_concat(f.[from], '_')) \
  || ' ON ' || quote(s.name) || '(' \
  || group_concat(quote(f.[from]) || fkey_collate_clause(f.[table], COALESCE(f.[to], p.[name]), s.name, f.[from]), ', ') \
  || ');', \
     f.[table] \
FROM sqlite_schema AS s, pragma_foreign_key_list(s.name) AS f \
LEFT JOIN pragma_table_info AS p ON (pk-1=seq AND p.arg=f.[table]) \
GROUP BY s.name, f.id \
ORDER BY (CASE WHEN {g} THEN f.[table] ELSE s.name END)",
            g = group as i32,
            // graphitesql's parser takes no string literal as a table name,
            // so the EXPLAIN text quotes identifiers with double quotes.
            qn = r#"'"' || replace(s.name, '"', '""') || '"'"#,
            qf = r#"'"' || replace(f.[from], '"', '""') || '"'"#,
        );
        let r = match conn.query(&sql) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("{}", raw_error_message(&e));
                return 0;
            }
        };
        let glob_ipk = "SEARCH * USING INTEGER PRIMARY KEY (rowid=?)";
        let mut prev: Option<String> = None;
        let mut out = String::new();
        for row in &r.rows {
            if matches!(row.first(), Some(Value::Null) | None)
                || matches!(row.get(1), Some(Value::Null) | None)
            {
                continue;
            }
            let eqp = text_of(row.first());
            let glob = text_of(row.get(1));
            let from = text_of(row.get(2));
            let target = text_of(row.get(3));
            let ci = text_of(row.get(4));
            let parent = text_of(row.get(5));
            let res = match conn.query(&eqp) {
                Ok(p) => p.rows.first().map(|pr| {
                    let plan = text_of(pr.get(3));
                    ext::str_glob(&glob, &plan) || ext::str_glob(glob_ipk, &plan)
                }),
                Err(e) => {
                    eprintln!("{}", raw_error_message(&e));
                    break;
                }
            };
            let Some(res) = res else {
                eprint!("Error: internal error");
                break;
            };
            if group
                && (verbose || !res)
                && prev
                    .as_deref()
                    .is_none_or(|p| !p.eq_ignore_ascii_case(&parent))
            {
                out.push_str(&format!(
                    "-- Parent table {}\n",
                    if parent.contains('\n') {
                        "(REDACTED)"
                    } else {
                        &parent
                    }
                ));
                prev = Some(parent.clone());
            }
            if !res {
                let t = if target.contains('\n') {
                    "(REDACTED)"
                } else {
                    &target
                };
                out.push_str(&format!("{indent}{ci} --> {t}\n"));
            } else if verbose {
                let f = if from.contains("*/") {
                    "(REDACTED)"
                } else {
                    &from
                };
                let t = if target.contains("*/") {
                    "(REDACTED)"
                } else {
                    &target
                };
                out.push_str(&format!(
                    "{indent}/* no extra indexes required for {f} -> {t} */\n"
                ));
            }
        }
        let _ = self.out.write_all(out.as_bytes());
        0
    }

    /// `.sha3sum ?OPTIONS? ?LIKE-PATTERN?`.
    fn dot_cmd_sha3sum(&mut self, conn: &mut Connection, args: &[String]) -> i32 {
        let mut like: Option<String> = None;
        let mut schema = false;
        let mut separate = false;
        let mut size = 224;
        let mut debug = false;
        for a in &args[1..] {
            if let Some(z) = a.strip_prefix('-') {
                let z = z.strip_prefix('-').unwrap_or(z);
                match z {
                    "schema" => schema = true,
                    "sha3-224" | "sha3-256" | "sha3-384" | "sha3-512" => {
                        size = z[5..].parse().unwrap_or(224);
                    }
                    "debug" => debug = true,
                    _ => {
                        eprintln!("Unknown option \"{a}\" on \"{}\"", args[0]);
                        let (h, _) = show_help(Some(&args[0]));
                        let _ = self.out.write_all(h.as_bytes());
                        return 1;
                    }
                }
            } else if like.is_some() {
                eprintln!("Usage: .sha3sum ?OPTIONS? ?LIKE-PATTERN?");
                return 1;
            } else {
                like = Some(a.clone());
                separate = true;
                if like_escape_sqlite(a) {
                    schema = true;
                }
            }
        }
        let list_sql = if schema {
            "SELECT lower(name) as tname FROM sqlite_schema WHERE type='table' AND coalesce(rootpage,0)>1 UNION ALL SELECT 'sqlite_schema' ORDER BY 1 collate nocase"
        } else {
            "SELECT lower(name) as tname FROM sqlite_schema WHERE type='table' AND coalesce(rootpage,0)>1 AND name NOT LIKE 'sqlite__%' ESCAPE '_' ORDER BY 1 collate nocase"
        };
        let tabs: Vec<String> = conn
            .query(list_sql)
            .map(|r| r.rows.iter().map(|row| text_of(row.first())).collect())
            .unwrap_or_default();
        let quote = |s: &str, q: char| -> String {
            let mut o = String::new();
            o.push(q);
            for ch in s.chars() {
                if ch == q {
                    o.push(q);
                }
                o.push(ch);
            }
            o.push(q);
            o
        };
        let mut sql = String::from("WITH [sha3sum$query](a,b) AS(");
        let mut sep = "VALUES(";
        let mut any = false;
        for tab in &tabs {
            if let Some(l) = &like
                && !ext::str_like(l, tab)
            {
                continue;
            }
            let q = if !tab.starts_with("sqlite_") {
                format!("SELECT * FROM {} NOT INDEXED;", quote(tab, '"'))
            } else if tab == "sqlite_schema" {
                "SELECT type,name,tbl_name,sql FROM sqlite_schema ORDER BY name;".into()
            } else if tab == "sqlite_sequence" {
                "SELECT name,seq FROM sqlite_sequence ORDER BY name;".into()
            } else if tab == "sqlite_stat1" {
                "SELECT tbl,idx,stat FROM sqlite_stat1 ORDER BY tbl,idx;".into()
            } else if tab == "sqlite_stat4" {
                format!("SELECT * FROM {tab} ORDER BY tbl, idx, rowid;\n")
            } else {
                String::new()
            };
            sql.push_str(sep);
            sql.push_str(&quote(&q, '\''));
            sql.push(',');
            sql.push_str(&quote(tab, '\''));
            sep = "),(";
            any = true;
        }
        let final_sql = if !any {
            if separate {
                None
            } else {
                Some(format!("SELECT lower(hex(sha3('',{size}))) AS hash"))
            }
        } else if separate {
            Some(format!(
                "{sql})) SELECT lower(hex(sha3_query(a,{size}))) AS hash, b AS label   FROM [sha3sum$query]"
            ))
        } else {
            Some(format!(
                "{sql})) SELECT lower(hex(sha3_query(group_concat(a,''),{size}))) AS hash   FROM [sha3sum$query]"
            ))
        };
        match final_sql {
            None => {}
            Some(s) if debug => {
                let _ = writeln!(self.out, "{s}");
            }
            Some(s) => {
                if let Err((ty, tail)) = self.shell_exec(conn, &s) {
                    eprintln!("{ty}: {tail}");
                    return 1;
                }
            }
        }
        0
    }

    /// `.stats ?ARG?`: graphitesql keeps no allocator or VM counters, so the
    /// settings are tracked (and shown by `.show`) but reports are empty.
    fn dot_cmd_stats(&mut self, args: &[String]) -> i32 {
        if args.len() == 1 {
            return 0;
        }
        let mut new = 0u8;
        for (ii, a) in args.iter().enumerate().skip(1) {
            let mut z = a.as_str();
            if let Some(r) = z.strip_prefix('-') {
                z = r;
                if z.starts_with('-') && z.len() > 1 {
                    z = &z[1..];
                }
            }
            match z {
                "stmt" => new |= STAT_STMT | STAT_VMSTEP,
                "xstmt" => new |= STAT_STMT | STAT_XSTMT | STAT_VMSTEP,
                "vmstep" => new |= STAT_VMSTEP,
                "mem" => new |= STAT_MEM,
                "xmem" => new |= STAT_XMEM | STAT_MEM,
                "io" => new |= STAT_IO,
                "all" => new |= STAT_ALL,
                "reset" => new |= STAT_RESET,
                "once" => return 0,
                "on" | "yes" | "ON" | "YES" => new |= STAT_ON,
                "off" | "no" | "OFF" | "NO" => new = 0,
                _ if z.starts_with(|c: char| c.is_ascii_digit()) => {
                    if boolean_value(z) {
                        new |= STAT_ON;
                    } else {
                        new = 0;
                    }
                }
                _ => {
                    self.dot_cmd_error(Some(ii), Some("unknown argument"), None);
                    return 1;
                }
            }
        }
        self.m_stats = new;
        0
    }

    /// The `stats:` line of `.show`.
    pub(crate) fn stats_setting(&self) -> String {
        let mut m = self.m_stats;
        if m == 0 {
            return " off".into();
        }
        let mut s = String::new();
        if m & STAT_ALL == STAT_ALL {
            s.push_str(" all");
            m &= !STAT_ALL;
        }
        if m & STAT_ON == STAT_ON {
            s.push_str(" on");
            m &= !STAT_ON;
        }
        if m & STAT_XSTMT != 0 {
            s.push_str(" xstmt");
        } else if m & STAT_STMT != 0 {
            s.push_str(" stmt");
        } else if m & STAT_VMSTEP != 0 {
            s.push_str(" vmstep");
        }
        if m & STAT_XMEM != 0 {
            s.push_str(" xmem");
        } else if m & STAT_MEM != 0 {
            s.push_str(" mem");
        }
        if m & STAT_IO != 0 {
            s.push_str(" io");
        }
        if m & STAT_RESET != 0 {
            s.push_str(" reset");
        }
        s
    }

    /// `.restore ?DB? FILE`: replace the main database with FILE's content.
    fn dot_cmd_restore(&mut self, conn: &mut Connection, args: &[String]) -> i32 {
        self.fail_if_safe_mode("cannot run .restore in safe mode");
        let (db, src) = match args.len() {
            2 => ("main", args[1].as_str()),
            3 => (args[1].as_str(), args[2].as_str()),
            _ => {
                eprintln!("Usage: .restore ?DB? FILE");
                return 1;
            }
        };
        if !db.eq_ignore_ascii_case("main") {
            eprintln!("Error: unknown database {db}");
            return 1;
        }
        let bytes = match std::fs::read(src) {
            Ok(b) => b,
            Err(_) => {
                eprintln!("Error: cannot open \"{src}\"");
                return 1;
            }
        };
        let bytes = if bytes.is_empty() {
            match Connection::open_memory().and_then(|c| c.serialize()) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("Error: {}", raw_error_message(&e));
                    return 1;
                }
            }
        } else {
            bytes
        };
        let file = self.filename.clone();
        let on_disk = !file.is_empty() && file != ":memory:" && self.open.mode == ext::OPEN_NORMAL;
        if on_disk {
            // Rewrite the database file, then reopen it.
            *conn = Connection::open_memory().expect("in-memory database");
            for suffix in ["-journal", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{file}{suffix}"));
            }
            if let Err(e) = std::fs::write(&file, &bytes) {
                eprintln!("Error: {e}");
                return 1;
            }
            self.db_open = false;
            self.open_db(conn, true);
            0
        } else {
            match conn.restore_from(&bytes) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("Error: {}", raw_error_message(&e));
                    1
                }
            }
        }
    }

    /// `.fullschema ?--indent?`: the schema plus the `sqlite_stat*` content.
    fn dot_cmd_fullschema(&mut self, conn: &mut Connection, args: &[String]) -> i32 {
        let mut schema_args = vec![String::from("schema")];
        let mut i = 1;
        while i < args.len() {
            if args[i] == "--indent" || args[i] == "-indent" {
                schema_args.push(String::from("--indent"));
            } else {
                eprintln!("Usage: .fullschema ?--indent?");
                return 1;
            }
            i += 1;
        }
        let _ = schema_args;
        // `shell_format_schema(..., --indent)` is not modelled; the text is
        // emitted as stored (like `.schema`).
        let rc = match conn.query(
            "SELECT sql FROM (SELECT sql sql, type type, name name, rowid x FROM sqlite_schema \
             UNION ALL SELECT sql, type, name, rowid FROM sqlite_temp_schema) \
             WHERE type!='meta' AND sql NOTNULL AND name NOT LIKE 'sqlite__%' ESCAPE '_' \
             ORDER BY x",
        ) {
            Ok(r) => {
                for row in &r.rows {
                    let sql = super::complete_sql(&text_of(row.first()), 8);
                    let _ = writeln!(self.out, "{sql};");
                }
                0
            }
            Err(e) => {
                eprintln!("Error: {}", raw_error_message(&e));
                1
            }
        };
        let has_stat = first_int(
            conn,
            "SELECT count(*) FROM sqlite_schema WHERE name GLOB 'sqlite_stat[134]'",
        ) > 0;
        if !has_stat {
            let _ = writeln!(self.out, "/* No STAT tables available */");
        } else {
            let _ = writeln!(self.out, "ANALYZE sqlite_schema;");
            let saved = self.mode.clone();
            self.mode_change(MODE_INSERT);
            for t in ["sqlite_stat1", "sqlite_stat4"] {
                if first_int(
                    conn,
                    &format!("SELECT count(*) FROM sqlite_schema WHERE name='{t}'"),
                ) > 0
                {
                    self.mode.spec.table_name = Some(t.to_string());
                    let _ = self.shell_exec(conn, &format!("SELECT * FROM {t}"));
                }
            }
            self.mode = saved;
            let _ = writeln!(self.out, "ANALYZE sqlite_schema;");
        }
        rc
    }

    /// `.recover`: emit SQL that rebuilds the database from what can be read.
    /// graphitesql reads the database through its normal b-tree layer, so
    /// this recovers every readable table (not pages the C recovery
    /// extension would salvage from a corrupt file).
    fn dot_cmd_recover(&mut self, conn: &mut Connection, args: &[String]) -> i32 {
        let mut unsafe_ = false;
        let mut no_rowids = false;
        let mut i = 1;
        while i < args.len() {
            let a = args[i].as_str();
            let z = a
                .strip_prefix("--")
                .or_else(|| a.strip_prefix('-'))
                .unwrap_or(a);
            match z {
                "ignore-freelist" => {}
                "no-rowids" => no_rowids = true,
                "unsafe" => unsafe_ = true,
                "lost-and-found" if i + 1 < args.len() => i += 1,
                _ => {
                    eprintln!("unexpected option: {a}");
                    let (h, _) = show_help(Some("recover"));
                    let _ = self.out.write_all(h.as_bytes());
                    return 1;
                }
            }
            i += 1;
        }
        let mut out = String::new();
        out.push_str(".dbconfig defensive off\n");
        if !unsafe_ {
            out.push_str(".safe\n");
        }
        out.push_str("BEGIN;\nPRAGMA writable_schema = on;\nPRAGMA foreign_keys = off;\n");
        let enc = first_text(conn, "PRAGMA encoding").unwrap_or_else(|| "UTF-8".into());
        out.push_str(&format!("PRAGMA encoding = '{enc}';\n"));
        for p in ["page_size", "auto_vacuum", "user_version", "application_id"] {
            let v = first_text(conn, &format!("PRAGMA {p}")).unwrap_or_default();
            out.push_str(&format!("PRAGMA {p} = '{v}';\n"));
        }
        let Ok(objs) = conn.query("SELECT type, name, tbl_name, sql FROM sqlite_schema") else {
            eprintln!("Error: unable to read the database schema");
            return 1;
        };
        let q = |s: &str| format!("'{}'", s.replace('\'', "''"));
        // Phase 1 (`recoverWriteSchema1`): tables (sqlite_sequence first) and
        // UNIQUE indexes, in schema order.
        let mut phase1: Vec<(bool, &Vec<Value>)> = Vec::new();
        let mut later = String::new();
        for row in &objs.rows {
            let ty = text_of(row.first());
            let sql = text_of(row.get(3));
            if !ext::str_glob("CREATE *", &sql) {
                continue;
            }
            let unique_idx = ty == "index" && ext::str_like("%unique%", &sql);
            if ty == "table" || unique_idx {
                phase1.push((ty == "table", row));
            } else {
                later.push_str(&format!("{sql};\n"));
            }
        }
        phase1.sort_by_key(|(tbl, row)| (!*tbl, text_of(row.get(1)) != "sqlite_sequence"));
        let mut tables: Vec<String> = Vec::new();
        for (is_tbl, row) in &phase1 {
            let name = text_of(row.get(1));
            let sql = text_of(row.get(3));
            let virt = ext::str_like("create virtual%", &sql);
            if virt {
                out.push_str(&format!(
                    "INSERT INTO sqlite_schema VALUES('table', {0}, {0}, 0, {1});\n",
                    q(&name),
                    q(&sql)
                ));
            } else {
                out.push_str(&format!("{sql};\n"));
                if *is_tbl {
                    tables.push(name);
                }
            }
        }
        // The data (`recoverWriteData`), sqlite_sequence last.
        tables.sort_by_key(|t| t == "sqlite_sequence");
        for name in &tables {
            let Ok(info) = conn.query(&format!(
                "SELECT name, pk, type FROM pragma_table_info({})",
                q(name)
            )) else {
                continue;
            };
            let cols: Vec<String> = info.rows.iter().map(|r| text_of(r.first())).collect();
            let pks: Vec<&Vec<Value>> = info
                .rows
                .iter()
                .filter(|r| matches!(r.get(1), Some(Value::Integer(p)) if *p > 0))
                .collect();
            let ipk = pks.len() == 1 && text_of(pks[0].get(2)).eq_ignore_ascii_case("integer");
            let without_rowid = first_int(
                conn,
                &format!(
                    "SELECT count(*) FROM pragma_table_list WHERE wr AND name={}",
                    q(name)
                ),
            ) > 0;
            let use_rowid = !without_rowid && !ipk;
            let ident = |c: &str| format!("\"{}\"", c.replace('"', "\"\""));
            let mut collist: Vec<String> = Vec::new();
            let mut sel: Vec<String> = Vec::new();
            if use_rowid {
                collist.push("_rowid_".into());
                sel.push(
                    if no_rowids {
                        "quote(NULL)"
                    } else {
                        "quote(_rowid_)"
                    }
                    .into(),
                );
            }
            for c in &cols {
                collist.push(q(c));
                sel.push(format!("quote({})", ident(c)));
            }
            let order = if without_rowid {
                ""
            } else {
                " ORDER BY _rowid_"
            };
            let Ok(data) = conn.query(&format!(
                "SELECT {} FROM {}{order}",
                sel.join(", "),
                ident(name)
            )) else {
                continue;
            };
            if name == "sqlite_sequence" {
                out.push_str("DELETE FROM sqlite_sequence;\n");
            }
            for r in &data.rows {
                let vals: Vec<String> = r.iter().map(|v| text_of(Some(v))).collect();
                out.push_str(&format!(
                    "INSERT OR IGNORE INTO {}({}) VALUES ({});\n",
                    q(name),
                    collist.join(", "),
                    vals.join(", ")
                ));
            }
        }
        out.push_str(&later);
        out.push_str("PRAGMA writable_schema = off;\nCOMMIT;\n");
        let _ = self.out.write_all(out.as_bytes());
        0
    }

    /// `process_sqliterc`: run `-init FILE`, else `~/.sqliterc` (or the XDG
    /// `sqlite3/sqliterc`).
    pub(crate) fn process_sqliterc(
        &mut self,
        conn: &mut Connection,
        override_file: Option<&str>,
        interactive: bool,
    ) {
        let path = match override_file {
            Some(f) => f.to_string(),
            None => {
                let xdg = std::env::var("XDG_CONFIG_HOME")
                    .ok()
                    .filter(|s| !s.is_empty())
                    .map(|d| format!("{d}/sqlite3/sqliterc"))
                    .or_else(|| {
                        std::env::var("HOME")
                            .ok()
                            .map(|h| format!("{h}/.config/sqlite3/sqliterc"))
                    })
                    .filter(|p| std::path::Path::new(p).exists());
                match xdg {
                    Some(p) => p,
                    None => match std::env::var("HOME") {
                        Ok(h) if !h.is_empty() => format!("{h}/.sqliterc"),
                        _ => {
                            eprintln!(
                                "-- warning: cannot find home directory; cannot read ~/.sqliterc"
                            );
                            return;
                        }
                    },
                }
            }
        };
        match File::open(&path) {
            Ok(f) => {
                if interactive {
                    eprintln!("-- Loading resources from {path}");
                }
                let saved = self.lineno;
                let r = self.process_input(conn, Box::new(BufReader::new(f)), &path, false);
                self.lineno = saved;
                if r != 0 && self.bail {
                    std::process::exit(1);
                }
            }
            Err(_) => {
                if override_file.is_some() {
                    eprintln!("cannot open: \"{path}\"");
                    if self.bail {
                        std::process::exit(1);
                    }
                }
            }
        }
    }
}

/// The absolute pathname SQLite reports for a database file.
pub fn full_path(file: &str) -> String {
    if file.is_empty() || file == ":memory:" {
        return String::new();
    }
    match std::fs::canonicalize(file) {
        Ok(p) => p.to_string_lossy().into_owned(),
        Err(_) => match std::env::current_dir() {
            Ok(d) if !file.starts_with('/') => d.join(file).to_string_lossy().into_owned(),
            _ => file.to_string(),
        },
    }
}

/// `sqlite3_strlike("sqlite\_%", z, '\\') == 0`.
fn like_escape_sqlite(z: &str) -> bool {
    z.len() >= 7 && z[..7].eq_ignore_ascii_case("sqlite_")
}

pub const STAT_VMSTEP: u8 = 0x01;
pub const STAT_STMT: u8 = 0x02;
pub const STAT_MEM: u8 = 0x04;
pub const STAT_XSTMT: u8 = 0x08;
pub const STAT_XMEM: u8 = 0x10;
pub const STAT_IO: u8 = 0x20;
pub const STAT_ON: u8 = 0x17;
pub const STAT_ALL: u8 = 0x7f;
pub const STAT_RESET: u8 = 0x80;
