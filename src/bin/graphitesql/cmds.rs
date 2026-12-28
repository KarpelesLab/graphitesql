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
            | "connection"
            | "version"
            | "vfsinfo"
            | "vfslist"
            | "vfsname"
            | "width"
    )
}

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

pub(crate) fn first_text(conn: &Connection, sql: &str) -> Option<String> {
    let r = conn.query(sql).ok()?;
    r.rows.first().map(|row| text_of(row.first()))
}

pub(crate) fn first_int(conn: &Connection, sql: &str) -> i64 {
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
                    crate::cli_exit(1);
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
            "dbconfig" => self.dot_cmd_dbconfig(conn, args),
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
                    self.open_db(conn, false);
                    conn.set_stmt_scanstatus(self.scanstats != 0);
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
            "log" => self.dot_cmd_log(args),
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
            "trace" => self.dot_cmd_trace(args),
            "auth" => self.dot_cmd_auth(conn, args),
            "connection" => self.dot_cmd_connection(conn, args),
            "excel" | "www" => {
                eprintln!(
                    "Error: .{full} is not supported by graphitesql (no system browser/spreadsheet hook)"
                );
                1
            }
            "archive" => {
                self.open_db(conn, false);
                self.fail_if_safe_mode("cannot run .archive in safe mode");
                self.ar_dot_command(conn, false, args)
            }
            "load" | "expert" | "imposter" | "session" | "filectrl" | "intck" | "selftest"
            | "testctrl" | "unmodule" | "fullschema" => {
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
            let r = conn.query("SELECT data FROM sqlite_dbpage WHERE pgno=1");
            // The prepare fails when the database cannot be opened.
            if let Err(e) = &r
                && matches!(e.code(), 5 | 26)
            {
                eprintln!("error: {}", raw_error_message(e));
                return 1;
            }
            r.ok()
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
    fn dot_cmd_dbconfig(&mut self, conn: &Connection, args: &[String]) -> i32 {
        let mut out = String::new();
        let mut found = false;
        for (name, dflt) in DBCONFIG {
            if args.len() > 1 && args[1] != name {
                continue;
            }
            let key = name.to_string();
            if args.len() >= 3 {
                let v = boolean_value(&args[2]);
                // The double-quoted-string settings are live engine options.
                match name {
                    "dqs_dml" => conn.set_dqs_dml(v),
                    "dqs_ddl" => conn.set_dqs_ddl(v),
                    "defensive" => conn.set_defensive(v),
                    "trigger_eqp" => conn.set_trigger_eqp(v),
                    "stmt_scanstatus" => conn.set_stmt_scanstatus(v),
                    _ => {}
                }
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
        let indent = args.len() == 2 && super::option_match(&args[1], "indent");
        if args.len() != 1 && !indent {
            eprintln!("Usage: .fullschema ?--indent?");
            return 1;
        }
        let rc = match conn.query(
            "SELECT sql FROM (SELECT sql sql, type type, name name, rowid x FROM sqlite_schema \
             UNION ALL SELECT sql, type, name, rowid FROM sqlite_temp_schema) \
             WHERE type!='meta' AND sql NOTNULL AND name NOT LIKE 'sqlite__%' ESCAPE '_' \
             ORDER BY x",
        ) {
            Ok(r) => {
                for row in &r.rows {
                    let sql = super::format_schema(
                        &super::complete_sql(&text_of(row.first()), 8),
                        indent as i64,
                    );
                    let _ = writeln!(self.out, "{sql};");
                }
                0
            }
            // `shell_exec` without an error message: the database could
            // not be opened.
            Err(e) if matches!(e.code(), 5 | 26) => e.code(),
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
                    crate::cli_exit(1);
                }
            }
            Err(_) => {
                if override_file.is_some() {
                    eprintln!("cannot open: \"{path}\"");
                    if self.bail {
                        crate::cli_exit(1);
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
