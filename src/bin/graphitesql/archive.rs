//! `.archive` / `-A` (shell.c.in `arDotCommand`): create, update, list,
//! extract and remove the members of an SQL archive (an `sqlar` table) or a
//! ZIP archive (through the `zipfile` virtual table), plus the shell's ZIP
//! open mode (`deduceDatabaseType`, `-zip`, `.open --zip`).

use super::*;
use graphitesql::exec::eval::Params;

/// `AR_CMD_*`.
const AR_CMD_CREATE: u8 = 1;
const AR_CMD_UPDATE: u8 = 2;
const AR_CMD_INSERT: u8 = 3;
const AR_CMD_EXTRACT: u8 = 4;
const AR_CMD_LIST: u8 = 5;
const AR_CMD_HELP: u8 = 6;
const AR_CMD_REMOVE: u8 = 7;
/// `AR_SWITCH_*`.
const AR_SWITCH_VERBOSE: u8 = 8;
const AR_SWITCH_FILE: u8 = 9;
const AR_SWITCH_DIRECTORY: u8 = 10;
const AR_SWITCH_APPEND: u8 = 11;
const AR_SWITCH_DRYRUN: u8 = 12;
const AR_SWITCH_GLOB: u8 = 13;
const AR_SWITCH_DEBUG: u8 = 14;

/// `aSwitch[]`: long name, short letter, switch, takes an argument.
const A_SWITCH: &[(&str, u8, u8, bool)] = &[
    ("create", b'c', AR_CMD_CREATE, false),
    ("extract", b'x', AR_CMD_EXTRACT, false),
    ("insert", b'i', AR_CMD_INSERT, false),
    ("list", b't', AR_CMD_LIST, false),
    ("remove", b'r', AR_CMD_REMOVE, false),
    ("update", b'u', AR_CMD_UPDATE, false),
    ("help", b'h', AR_CMD_HELP, false),
    ("verbose", b'v', AR_SWITCH_VERBOSE, false),
    ("file", b'f', AR_SWITCH_FILE, true),
    ("append", b'a', AR_SWITCH_APPEND, true),
    ("directory", b'C', AR_SWITCH_DIRECTORY, true),
    ("dryrun", b'n', AR_SWITCH_DRYRUN, false),
    ("debug", 0, AR_SWITCH_DEBUG, false),
    ("glob", b'g', AR_SWITCH_GLOB, false),
];

/// `ArCommand`.
#[derive(Default)]
struct ArCommand {
    e_cmd: u8,
    b_verbose: bool,
    b_zip: bool,
    b_dry_run: u8,
    b_append: bool,
    b_glob: bool,
    from_cmd_line: bool,
    args: Vec<String>,
    z_src_table: Option<String>,
    z_file: Option<String>,
    z_dir: Option<String>,
}

/// `%Q`.
fn q_lit(s: Option<&str>) -> String {
    match s {
        None => String::from("NULL"),
        Some(s) => format!("'{}'", s.replace('\'', "''")),
    }
}

/// `%q`.
fn q_esc(s: &str) -> String {
    s.replace('\'', "''")
}

/// `deduceDatabaseType` (the ZIP part: a file whose last 22 bytes start an
/// end-of-central-directory record, or a missing / unreadable `*.zip` when
/// `dflt_zip`; everything else opens normally).
pub(crate) fn deduce_database_type(name: &str, dflt_zip: bool) -> u8 {
    use std::io::{Read, Seek, SeekFrom};
    let by_name = || {
        if dflt_zip && ext::str_like("%.zip", name) {
            ext::OPEN_ZIPFILE
        } else {
            ext::OPEN_NORMAL
        }
    };
    let Ok(mut f) = std::fs::File::open(name) else {
        return by_name();
    };
    let mut head = [0u8; 16];
    if f.read_exact(&mut head).is_ok() && &head == b"SQLite format 3\0" {
        return ext::OPEN_NORMAL;
    }
    let mut tail = [0u8; 22];
    let ok = f.seek(SeekFrom::End(-22)).is_ok() && f.read_exact(&mut tail).is_ok();
    if (ok && tail[..4] == [0x50, 0x4b, 0x05, 0x06])
        || (!ok && dflt_zip && ext::str_like("%.zip", name))
    {
        ext::OPEN_ZIPFILE
    } else {
        ext::OPEN_NORMAL
    }
}

/// The primary result code of an error (what `arDotCommand` returns, and so
/// the exit status of `-A`).
fn err_rc(e: &graphitesql::Error) -> i32 {
    use graphitesql::Error as E;
    match e {
        E::CantOpen(_) => 14,
        E::Corrupt(_) | E::CorruptCode(..) => 11,
        E::Constraint(_) | E::ConstraintCode(..) => 19,
        E::Busy | E::BusySnapshot => 5,
        E::Locked(_) => 6,
        E::Io(_) => 10,
        E::Abort(_) => 4,
        _ => 1,
    }
}

/// The database an archive command works on: the shell's, or one it opened.
fn ar_db<'a>(own: &'a mut Option<Connection>, conn: &'a mut Connection) -> &'a mut Connection {
    match own {
        Some(c) => c,
        None => conn,
    }
}

impl Shell {
    /// `CREATE VIRTUAL TABLE zip USING zipfile(<name>)` for a database opened
    /// in ZIP mode (the end of `open_db`).
    pub(crate) fn open_zip_table(&self, conn: &mut Connection, name: &str) {
        let _ = conn.execute(&format!(
            "CREATE VIRTUAL TABLE zip USING zipfile({});",
            q_lit(Some(name))
        ));
    }

    /// Write `b` to the shell's output (`pAr->out`).
    fn ar_out(&mut self, b: &str) {
        let _ = self.out.write_all(b.as_bytes());
    }

    /// Flush what `shell_putsnl()` printed while a statement ran.
    fn ar_puts(&mut self) {
        let p = shellfuncs::take_puts();
        if !p.is_empty() {
            let _ = self.out.write_all(&p);
        }
    }

    /// `arUsage`: the `.archive` help, to stderr or the output.
    fn ar_usage(&mut self, to_out: bool) -> i32 {
        let (text, _) = ext::show_help(Some("archive"));
        if to_out {
            self.ar_out(&text);
        } else {
            eprint!("{text}");
        }
        1
    }

    /// `arErrorMsg`.
    fn ar_error_msg(&self, cmd: &ArCommand, msg: &str) -> i32 {
        eprintln!("Error: {msg}");
        if cmd.from_cmd_line {
            eprintln!("Use \"-A\" for more help");
        } else {
            eprintln!("Use \".archive --help\" for more help");
        }
        1
    }

    /// `arProcessSwitch`.
    fn ar_process_switch(&self, cmd: &mut ArCommand, e: u8, arg: Option<&str>) -> i32 {
        match e {
            AR_CMD_CREATE..=AR_CMD_REMOVE => {
                if cmd.e_cmd != 0 {
                    return self.ar_error_msg(cmd, "multiple command options");
                }
                cmd.e_cmd = e;
            }
            AR_SWITCH_DRYRUN => {
                if cmd.b_dry_run < 2 {
                    cmd.b_dry_run = 1;
                }
            }
            AR_SWITCH_DEBUG => cmd.b_dry_run = 2,
            AR_SWITCH_GLOB => cmd.b_glob = true,
            AR_SWITCH_VERBOSE => cmd.b_verbose = true,
            AR_SWITCH_APPEND => {
                cmd.b_append = true;
                cmd.z_file = arg.map(String::from);
            }
            AR_SWITCH_FILE => cmd.z_file = arg.map(String::from),
            AR_SWITCH_DIRECTORY => cmd.z_dir = arg.map(String::from),
            _ => {}
        }
        0
    }

    /// `arParseCommand`.
    fn ar_parse_command(&mut self, az: &[String], cmd: &mut ArCommand) -> i32 {
        let n_arg = az.len();
        if n_arg <= 1 {
            eprintln!("Wrong number of arguments.  Usage:");
            return self.ar_usage(false);
        }
        let z = az[1].as_bytes();
        if z.first() != Some(&b'-') {
            // Traditional style [tar] invocation.
            let mut i_arg = 2;
            for &c in z {
                let Some(&(_, _, e, b_arg)) = A_SWITCH.iter().find(|s| s.1 == c && c != 0) else {
                    return self.ar_error_msg(cmd, &format!("unrecognized option: {}", c as char));
                };
                let mut arg = None;
                if b_arg {
                    if i_arg >= n_arg {
                        return self.ar_error_msg(
                            cmd,
                            &format!("option requires an argument: {}", c as char),
                        );
                    }
                    arg = Some(az[i_arg].as_str());
                    i_arg += 1;
                }
                if self.ar_process_switch(cmd, e, arg) != 0 {
                    return 1;
                }
            }
            cmd.args = az[i_arg.min(n_arg)..].to_vec();
        } else {
            let mut i_arg = 1;
            while i_arg < n_arg {
                let zs = az[i_arg].as_str();
                let z = zs.as_bytes();
                if z.first() != Some(&b'-') {
                    cmd.args = az[i_arg..].to_vec();
                    break;
                }
                let n = z.len();
                if z.get(1) != Some(&b'-') {
                    let mut i = 1;
                    while i < n {
                        let c = z[i];
                        let Some(&(_, _, e, b_arg)) = A_SWITCH.iter().find(|s| s.1 == c && c != 0)
                        else {
                            return self
                                .ar_error_msg(cmd, &format!("unrecognized option: {}", c as char));
                        };
                        let mut arg: Option<String> = None;
                        if b_arg {
                            if i < n - 1 {
                                arg = Some(String::from_utf8_lossy(&z[i + 1..]).into_owned());
                                i = n;
                            } else {
                                if i_arg >= n_arg - 1 {
                                    return self.ar_error_msg(
                                        cmd,
                                        &format!("option requires an argument: {}", c as char),
                                    );
                                }
                                i_arg += 1;
                                arg = Some(az[i_arg].clone());
                            }
                        }
                        if self.ar_process_switch(cmd, e, arg.as_deref()) != 0 {
                            return 1;
                        }
                        i += 1;
                    }
                } else if n == 2 {
                    cmd.args = az[i_arg + 1..].to_vec();
                    break;
                } else {
                    // A long option.
                    let opt = &zs[2..];
                    let mut matched: Option<(u8, bool)> = None;
                    for &(long, _, e, b_arg) in A_SWITCH {
                        if opt.len() <= long.len()
                            && long.as_bytes()[..opt.len()] == *opt.as_bytes()
                        {
                            if matched.is_some() {
                                return self.ar_error_msg(cmd, &format!("ambiguous option: {zs}"));
                            }
                            matched = Some((e, b_arg));
                        }
                    }
                    let Some((e, b_arg)) = matched else {
                        return self.ar_error_msg(cmd, &format!("unrecognized option: {zs}"));
                    };
                    let mut arg = None;
                    if b_arg {
                        if i_arg >= n_arg - 1 {
                            return self
                                .ar_error_msg(cmd, &format!("option requires an argument: {zs}"));
                        }
                        i_arg += 1;
                        arg = Some(az[i_arg].clone());
                    }
                    if self.ar_process_switch(cmd, e, arg.as_deref()) != 0 {
                        return 1;
                    }
                }
                i_arg += 1;
            }
        }
        if cmd.e_cmd == 0 {
            eprintln!("Required argument missing.  Usage:");
            return self.ar_usage(false);
        }
        0
    }

    /// Run a query of the archive command (`shellPreparePrintf` + steps):
    /// the rows, or the error reported as the C helpers do.
    fn ar_query(
        &mut self,
        db: &mut Connection,
        sql: &str,
        params: &Params,
    ) -> Result<Vec<Vec<Value>>, i32> {
        let r = db.query_params(sql, params);
        self.ar_puts();
        match r {
            Ok(r) => Ok(r.rows),
            Err(e) => {
                let msg = raw_error_message(&e);
                if is_prepare_error(&e, &msg, sql) {
                    eprintln!("sql error: {msg} (1)");
                } else {
                    eprintln!("SQL error: {msg}");
                }
                Err(1)
            }
        }
    }

    /// `arExecSql`.
    fn ar_exec_sql(&mut self, cmd: &ArCommand, db: &mut Connection, sql: &str) -> i32 {
        if cmd.b_dry_run != 0 {
            self.ar_out(&format!("{sql}\n"));
            return 0;
        }
        let r = db.execute_batch(sql);
        self.ar_puts();
        match r {
            Ok(()) => 0,
            Err(e) => {
                cli_stdout(format!("ERROR: {}\n", raw_error_message(&e)).as_bytes());
                err_rc(&e)
            }
        }
    }

    /// `arCheckEntries` (strips trailing `/` from the arguments).
    fn ar_check_entries(&mut self, cmd: &mut ArCommand, db: &mut Connection) -> i32 {
        if cmd.args.is_empty() {
            return 0;
        }
        let src = cmd.z_src_table.clone().unwrap_or_default();
        let sel = if cmd.b_glob {
            format!("SELECT name FROM {src} WHERE glob($name,name)")
        } else {
            format!("SELECT name FROM {src} WHERE name=$name")
        };
        for i in 0..cmd.args.len() {
            let z = cmd.args[i].trim_end_matches('/').to_string();
            cmd.args[i] = z.clone();
            let params = Params {
                positional: Vec::new(),
                named: vec![(String::from("$name"), Value::Text(z.as_str().into()))],
            };
            match self.ar_query(db, &sel, &params) {
                Err(rc) => return rc,
                Ok(rows) if rows.is_empty() => {
                    eprintln!("not found in archive: {z}");
                    return 1;
                }
                Ok(_) => {}
            }
        }
        0
    }

    /// `arWhereClause`.
    fn ar_where_clause(cmd: &ArCommand) -> String {
        if cmd.args.is_empty() {
            return String::from("1");
        }
        let mut z1 = String::from(if cmd.b_glob { "" } else { "name IN(" });
        let mut z2 = String::new();
        let (mut sep1, mut sep2) = ("", "");
        for z in &cmd.args {
            let n = z.len();
            if cmd.b_glob {
                z1.push_str(&format!("{sep2}name GLOB '{}'", q_esc(z)));
                z2.push_str(&format!(
                    "{sep2}substr(name,1,{}) GLOB '{}/'",
                    n + 1,
                    q_esc(z)
                ));
            } else {
                z1.push_str(&format!("{sep1}'{}'", q_esc(z)));
                z2.push_str(&format!("{sep2}substr(name,1,{}) = '{}/'", n + 1, q_esc(z)));
            }
            sep1 = ", ";
            sep2 = " OR ";
        }
        format!(
            "({z1}{} OR (name GLOB '*/*' AND ({z2}))) ",
            if cmd.b_glob { "" } else { ")" }
        )
    }

    /// `arListCommand`.
    fn ar_list_command(&mut self, cmd: &mut ArCommand, db: &mut Connection) -> i32 {
        let rc = self.ar_check_entries(cmd, db);
        if rc != 0 {
            return rc;
        }
        let cols = if cmd.b_verbose {
            "lsmode(mode), sz, datetime(mtime, 'unixepoch'), name"
        } else {
            "name"
        };
        let sql = format!(
            "SELECT {cols} FROM {} WHERE {}",
            cmd.z_src_table.as_deref().unwrap_or_default(),
            Self::ar_where_clause(cmd)
        );
        if cmd.b_dry_run != 0 {
            self.ar_out(&format!("{sql}\n"));
            return 0;
        }
        let rows = match self.ar_query(db, &sql, &Params::default()) {
            Ok(r) => r,
            Err(rc) => return rc,
        };
        let text = |v: Option<&Value>| match v {
            None | Some(Value::Null) => String::new(),
            Some(v) => qrf_text(v),
        };
        for row in rows {
            if cmd.b_verbose {
                let sz = match row.get(1) {
                    Some(Value::Integer(i)) => *i as i32,
                    Some(Value::Real(r)) => *r as i64 as i32,
                    Some(v @ (Value::Text(_) | Value::Blob(_))) => {
                        leading_int(&qrf_text(v)).unwrap_or(0) as i32
                    }
                    _ => 0,
                };
                let szs = if sz >= 0 {
                    format!(" {sz}")
                } else {
                    sz.to_string()
                };
                self.ar_out(&format!(
                    "{} {szs:>10}  {}  {}\n",
                    text(row.first()),
                    text(row.get(2)),
                    text(row.get(3))
                ));
            } else {
                self.ar_out(&format!("{}\n", text(row.first())));
            }
        }
        0
    }

    /// `arRemoveCommand`.
    fn ar_remove_command(&mut self, cmd: &mut ArCommand, db: &mut Connection) -> i32 {
        // A NULL zWhere formats as "" (and the DELETE fails to parse).
        let mut z_where = String::new();
        if !cmd.args.is_empty() {
            let rc = self.ar_check_entries(cmd, db);
            if rc != 0 {
                return rc;
            }
            z_where = Self::ar_where_clause(cmd);
        }
        let sql = format!(
            "DELETE FROM {} WHERE {z_where};",
            cmd.z_src_table.as_deref().unwrap_or_default()
        );
        if cmd.b_dry_run != 0 {
            self.ar_out(&format!("{sql}\n"));
            return 0;
        }
        if db.execute_batch("SAVEPOINT ar;").is_err() {
            return 1;
        }
        let r = db.execute_batch(&sql);
        self.ar_puts();
        let rc = match &r {
            Err(_) => {
                let _ = db.execute_batch("ROLLBACK TO ar; RELEASE ar;");
                1
            }
            Ok(()) => i32::from(db.execute_batch("RELEASE ar;").is_err()),
        };
        if let Err(e) = r {
            cli_stdout(format!("ERROR: {}\n", raw_error_message(&e)).as_bytes());
        }
        rc
    }

    /// `arExtractCommand`.
    fn ar_extract_command(&mut self, cmd: &mut ArCommand, db: &mut Connection) -> i32 {
        let rc = self.ar_check_entries(cmd, db);
        if rc != 0 {
            return rc;
        }
        let z_where = Self::ar_where_clause(cmd);
        let z_dir = match &cmd.z_dir {
            Some(d) => format!("{d}/"),
            None => String::new(),
        };
        let extra = if cmd.b_zip {
            "data"
        } else {
            "sqlar_uncompress(data, sz)"
        };
        let sql = format!(
            "WITH dest(dpath,dlen) AS (\n  SELECT realpath($dir) || '/',\n  1+length(realpath($dir))\n)\n\
             SELECT\n    ($dir || name),\n    CASE $dryrun\n      WHEN 0 THEN writefile($dir||name, {extra}, mode, mtime)\n      \
             WHEN 1 THEN 0\n      ELSE shell_putsnl(format('writefile(%Q,%s,%0o,%d)',$dir||name,quote({extra}),mode,mtime)) IS NULL\n      \
             END\n  FROM dest CROSS JOIN {}\n WHERE ({z_where})\n   AND (CASE $pass WHEN 0 THEN (mode&0xf000)<>0xa000\n                   \
             WHEN 1 THEN (mode&0xf000)=0xa000\n                   ELSE data IS NULL END)\n   \
             AND dpath=substr(realpath($dir||name),1,dlen)\n   AND name NOT GLOB '*..[/\\]*'\n",
            cmd.z_src_table.as_deref().unwrap_or_default()
        );
        for i in 0..3 {
            if cmd.b_dry_run >= 2 {
                self.ar_out(&format!("*** BEGIN PASS {} ***\n", i + 1));
            }
            if cmd.b_dry_run != 0 && i == 0 {
                self.ar_out(&format!("{sql}\n"));
            }
            let params = Params {
                positional: Vec::new(),
                named: vec![
                    (String::from("$dir"), Value::Text(z_dir.as_str().into())),
                    (
                        String::from("$dryrun"),
                        Value::Integer(cmd.b_dry_run as i64),
                    ),
                    (String::from("$pass"), Value::Integer(i)),
                ],
            };
            let rows = match self.ar_query(db, &sql, &params) {
                Ok(r) => r,
                Err(rc) => return rc,
            };
            if i == 0 && cmd.b_verbose {
                for row in &rows {
                    let t = match row.first() {
                        None | Some(Value::Null) => String::new(),
                        Some(v) => qrf_text(v),
                    };
                    self.ar_out(&format!("{t}\n"));
                }
            }
            if cmd.b_dry_run == 1 {
                break;
            }
            if cmd.b_dry_run >= 2 {
                self.ar_out(&format!("*** END PASS {} ***\n", i + 1));
            }
        }
        0
    }

    /// `arCreateOrUpdateCommand`.
    fn ar_create_or_update(
        &mut self,
        cmd: &ArCommand,
        db: &mut Connection,
        b_update: bool,
        b_only_if_changed: bool,
    ) -> i32 {
        const Z_CREATE: &str = "CREATE TABLE IF NOT EXISTS sqlar(\n  name TEXT PRIMARY KEY,  -- name of the file\n  \
            mode INT,               -- access permissions\n  mtime INT,              -- last modification time\n  \
            sz INT,                 -- original file size\n  data BLOB               -- compressed content\n)";
        const Z_DROP: &str = "DROP TABLE IF EXISTS sqlar";
        self.ar_exec_sql(cmd, db, "PRAGMA page_size=512");
        let mut rc = self.ar_exec_sql(cmd, db, "SAVEPOINT ar;");
        if rc != 0 {
            return rc;
        }
        let mut z_temp = String::new();
        let z_tab: String;
        if cmd.b_zip {
            if let Some(f) = &cmd.z_file {
                let r: u64 = {
                    use std::hash::{BuildHasher, Hasher};
                    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
                    h.write_u128(
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map_or(0, |d| d.as_nanos()),
                    );
                    h.finish()
                };
                z_temp = format!("zip{r:016x}");
                z_tab = z_temp.clone();
                let sql = format!(
                    "CREATE VIRTUAL TABLE temp.{z_tab} USING zipfile({})",
                    q_lit(Some(f))
                );
                rc = self.ar_exec_sql(cmd, db, &sql);
            } else {
                z_tab = String::from("zip");
            }
        } else {
            z_tab = String::from("sqlar");
            if !b_update {
                rc = self.ar_exec_sql(cmd, db, Z_DROP);
            }
            if rc == 0 {
                rc = self.ar_exec_sql(cmd, db, Z_CREATE);
            }
        }
        let z_exists = if b_only_if_changed {
            format!(
                " AND NOT EXISTS(SELECT 1 FROM {z_tab} AS mem WHERE mem.name=disk.name \
                 AND mem.mtime=disk.mtime AND mem.mode=disk.mode)"
            )
        } else {
            String::new()
        };
        let name_expr = if cmd.b_verbose {
            "shell_putsnl(name)"
        } else {
            "name"
        };
        for a in &cmd.args {
            if rc != 0 {
                break;
            }
            let dir = q_lit(cmd.z_dir.as_deref());
            let sql = if cmd.b_zip {
                format!(
                    "REPLACE INTO {z_tab}(name,mode,mtime,data)\n  SELECT\n    {name_expr},\n    mode,\n    mtime,\n    data\n  \
                     FROM fsdir({},{dir}) AS disk\n  WHERE lsmode(mode) NOT LIKE '?%'{z_exists};",
                    q_lit(Some(a))
                )
            } else {
                format!(
                    "REPLACE INTO {z_tab}(name,mode,mtime,sz,data)\n  SELECT\n    {name_expr},\n    mode,\n    mtime,\n    \
                     CASE substr(lsmode(mode),1,1)\n      WHEN '-' THEN length(data)\n      WHEN 'd' THEN 0\n      \
                     ELSE -1 END,\n    sqlar_compress(data)\n  FROM fsdir({},{dir}) AS disk\n  \
                     WHERE lsmode(mode) NOT LIKE '?%'{z_exists};",
                    q_lit(Some(a))
                )
            };
            rc = self.ar_exec_sql(cmd, db, &sql);
        }
        if rc != 0 {
            let _ = db.execute_batch("ROLLBACK TO ar; RELEASE ar;");
        } else {
            rc = self.ar_exec_sql(cmd, db, "RELEASE ar;");
            if cmd.b_zip && cmd.z_file.is_some() {
                self.ar_exec_sql(cmd, db, &format!("DROP TABLE {z_temp}"));
            }
        }
        rc
    }

    /// `arDotCommand`: `.archive ARGS` (`from_cmd_line` false) or `-A ARGS`.
    /// `az[0]` is the command word.
    pub(crate) fn ar_dot_command(
        &mut self,
        conn: &mut Connection,
        from_cmd_line: bool,
        az: &[String],
    ) -> i32 {
        let mut cmd = ArCommand {
            from_cmd_line,
            ..ArCommand::default()
        };
        let rc = self.ar_parse_command(az, &mut cmd);
        if rc != 0 {
            return rc;
        }
        let mut own: Option<Connection> = None;
        let e_db_type = match &cmd.z_file {
            Some(f) => deduce_database_type(f, true),
            None => self.open.mode,
        };
        if e_db_type == ext::OPEN_ZIPFILE {
            if cmd.e_cmd == AR_CMD_REMOVE
                && let Some(f) = cmd.z_file.clone()
            {
                // The zipfile() table-valued function is read-only: remove
                // entries through a writable "zip" table in a private
                // database.
                let mut c = Connection::open_memory().expect("in-memory database");
                c.register_shell_modules(true);
                if let Err(e) = c.execute(&format!(
                    "CREATE VIRTUAL TABLE zip USING zipfile({})",
                    q_lit(Some(&f))
                )) {
                    eprintln!("cannot open file: {f} ({})", raw_error_message(&e));
                    return 1;
                }
                own = Some(c);
            }
            if matches!(cmd.e_cmd, AR_CMD_EXTRACT | AR_CMD_LIST | AR_CMD_REMOVE) {
                cmd.z_src_table = Some(match &cmd.z_file {
                    Some(f) if cmd.e_cmd != AR_CMD_REMOVE => format!("zipfile({})", q_lit(Some(f))),
                    _ => String::from("zip"),
                });
            }
            cmd.b_zip = true;
        } else if let Some(f) = cmd.z_file.clone() {
            let writable = matches!(
                cmd.e_cmd,
                AR_CMD_CREATE | AR_CMD_INSERT | AR_CMD_REMOVE | AR_CMD_UPDATE
            );
            if cmd.b_dry_run != 0 {
                self.ar_out(&format!(
                    "-- open database '{f}'{}\n",
                    if cmd.b_append { " using 'apndvfs'" } else { "" }
                ));
            }
            if cmd.b_append {
                eprintln!("cannot open file: {f} (no such vfs: apndvfs)");
                return 1;
            }
            let path = std::path::Path::new(&f);
            let has_content = path.metadata().is_ok_and(|m| m.is_file() && m.len() > 0);
            let opened = if writable {
                if has_content {
                    Connection::open(&f)
                } else {
                    Connection::create(&f)
                }
            } else if path.exists() {
                // sqlite3_open_v2 reads nothing yet: a file that is not a
                // database fails later, as a database without an sqlar table.
                if has_content {
                    Connection::open_readonly(&f).or_else(|_| Connection::open_memory())
                } else {
                    Connection::open_memory()
                }
            } else {
                Err(graphitesql::Error::CantOpen(String::from(
                    "unable to open database file",
                )))
            };
            match opened {
                Ok(mut c) => {
                    c.set_dqs_dml(false);
                    c.set_dqs_ddl(false);
                    // sqlite3_fileio_init + sqlite3_sqlar_init + shell_putsnl.
                    self.register_functions(&mut c);
                    own = Some(c);
                }
                Err(e) => {
                    let m = match &e {
                        graphitesql::Error::CantOpen(_) => {
                            String::from("unable to open database file")
                        }
                        _ => raw_error_message(&e),
                    };
                    eprintln!("cannot open file: {f} ({m})");
                    return err_rc(&e);
                }
            }
        }
        let db = ar_db(&mut own, conn);
        if cmd.z_src_table.is_none() && !cmd.b_zip && cmd.e_cmd != AR_CMD_HELP {
            let has_sqlar = db
                .query("SELECT 1 FROM pragma_table_info('sqlar') WHERE name='name'")
                .is_ok_and(|r| !r.rows.is_empty());
            if cmd.e_cmd != AR_CMD_CREATE && !has_sqlar {
                eprintln!("database does not contain an 'sqlar' table");
                return 1;
            }
            cmd.z_src_table = Some(String::from("sqlar"));
        }
        match cmd.e_cmd {
            AR_CMD_CREATE => self.ar_create_or_update(&cmd, db, false, false),
            AR_CMD_EXTRACT => self.ar_extract_command(&mut cmd, db),
            AR_CMD_LIST => self.ar_list_command(&mut cmd, db),
            AR_CMD_HELP => {
                self.ar_usage(true);
                0
            }
            AR_CMD_INSERT => self.ar_create_or_update(&cmd, db, true, false),
            AR_CMD_REMOVE => self.ar_remove_command(&mut cmd, db),
            _ => self.ar_create_or_update(&cmd, db, true, true),
        }
    }
}
