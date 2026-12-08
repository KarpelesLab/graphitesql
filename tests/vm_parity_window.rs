//! Parity gates for window functions on the SQLite-port VM (window.c:
//! `sqlite3WindowRewrite`, `sqlite3WindowCodeInit`, `sqlite3WindowCodeStep`
//! with every frame type and EXCLUDE clause, the built-in window functions
//! and aggregate windows with xInverse).
//!
//! * `explain_matches_sqlite`: `EXPLAIN` of every corpus statement must be
//!   byte-identical to the `sqlite3` 3.55.0 oracle, and the statement must
//!   compile on the VM.
//! * `results_match_sqlite`: every statement of the script runs on the VM
//!   (forced on, and it must compile there), on graphite's legacy executor
//!   and on the oracle; the VM's rows must equal the oracle's, row order
//!   included, and the database the VM wrote must pass `integrity_check`.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The schema both tests run against.
const SCHEMA: &[&str] = &[
    "create table t1(a int, b int, c text, d real)",
    "create table t2(x text, y int)",
    "create table e(k int)",
    "create table t3(p text collate nocase, q int, r)",
    "create index t3q on t3(q)",
];

/// Statements whose bytecode must match.
const CORPUS: &[&str] = &[
    "select a, row_number() over (order by a) from t1",
    "select a, b, row_number() over (partition by b order by a) from t1",
    "select a, rank() over (order by b), dense_rank() over (order by b) from t1",
    "select a, b, percent_rank() over (order by b), cume_dist() over (order by b) from t1",
    "select a, ntile(3) over (order by a) from t1",
    "select a, ntile(4) over (partition by b order by a) from t1",
    "select a, sum(a) over (order by a) from t1",
    "select a, sum(a) over () from t1",
    "select a, sum(a) over (partition by b) from t1",
    "select a, count(*) over (order by b) from t1",
    "select a, sum(a) over (order by a rows between 1 preceding and 1 following) from t1",
    "select a, sum(a) over (order by a rows between 2 preceding and current row) from t1",
    "select a, sum(a) over (order by a rows between current row and 2 following) from t1",
    "select a, sum(a) over (order by a rows between 1 following and 3 following) from t1",
    "select a, sum(a) over (order by a rows between 3 preceding and 1 preceding) from t1",
    "select a, sum(a) over (order by a rows between unbounded preceding and 1 preceding) from t1",
    "select a, sum(a) over (order by a rows between 2 following and unbounded following) from t1",
    "select a, sum(a) over (order by a rows between current row and unbounded following) from t1",
    "select a, b, sum(a) over (order by b range between 1 preceding and 1 following) from t1",
    "select a, b, sum(a) over (order by b range between current row and 1 following) from t1",
    "select a, b, sum(a) over (order by b desc range between 1 preceding and current row) from t1",
    "select a, b, sum(a) over (order by b groups between 1 preceding and 1 following) from t1",
    "select a, b, sum(a) over (order by b groups between current row and unbounded following) from t1",
    "select a, b, sum(a) over (order by b rows between unbounded preceding and unbounded following exclude current row) from t1",
    "select a, b, sum(a) over (order by b range between unbounded preceding and current row exclude group) from t1",
    "select a, b, sum(a) over (order by b range between unbounded preceding and current row exclude ties) from t1",
    "select a, b, group_concat(c) over (partition by b order by a) from t1",
    "select a, max(a) over (order by a rows between 2 preceding and current row) from t1",
    "select a, min(d) over (order by a rows between 1 preceding and 1 following) from t1",
    "select a, max(d) over (partition by b) from t1",
    "select a, first_value(c) over (order by a) from t1",
    "select a, last_value(c) over (order by a rows between current row and 2 following) from t1",
    "select a, nth_value(c, 2) over (order by a) from t1",
    "select a, nth_value(c, 3) over (partition by b order by a rows between unbounded preceding and unbounded following) from t1",
    "select a, lead(a) over (order by a), lag(a) over (order by a) from t1",
    "select a, lead(a, 2, -1) over (order by a), lag(c, 2, 'x') over (partition by b order by a) from t1",
    "select a, avg(d) over (order by a rows 2 preceding) from t1",
    "select a, total(d) over (partition by b order by a) from t1",
    "select row_number() over () from t1",
    "select x, sum(y) over w from t2 window w as (partition by x order by y)",
    "select x, sum(y) over (w rows between 1 preceding and current row) from t2 window w as (order by y)",
    "select x, y, row_number() over (order by y) from t2 order by x",
    "select x, y, row_number() over (order by y) as rn from t2 order by rn desc",
    "select b, sum(a), row_number() over (order by sum(a)) from t1 group by b",
    "select b, count(*), sum(count(*)) over () from t1 group by b",
    "select a, sum(a) filter (where a > 3) over (order by a) from t1",
    "select a, count(c) over (order by a range between 2 preceding and 2 following) from t1",
    "select a from t1 order by row_number() over (order by a desc)",
    "select a, row_number() over (order by a) from t1 limit 3",
    "select a, row_number() over (order by a) from t1 limit 3 offset 2",
    "select distinct b, count(*) over (partition by b) from t1",
    "select a, json_group_array(a) over (order by a rows between 1 preceding and current row) from t1",
    "select a, sum(a) over (order by a), sum(a) over (order by a desc) from t1",
    "select a, row_number() over (order by a), rank() over (order by b) from t1",
    "select k, row_number() over () from e",
    "select a, ntile(0) over () from t1",
    "select a, nth_value(a, 0) over () from t1",
    "select a, sum(a) over (rows between -1 preceding and current row) from t1",
    "select x, string_agg(x, ',') over (order by y rows between unbounded preceding and current row) from t2",
    "select a, b, sum(a) over (partition by b order by a range between unbounded preceding and unbounded following) from t1",
    "select a, d, sum(a) over (order by d range between 2 preceding and 2 following) from t1",
    "select a, d, sum(a) over (order by d desc range between 1.5 preceding and 0.5 following) from t1",
    "select a, d, count(*) over (order by d nulls last range between 1 preceding and 1 following) from t1",
    "select a, d, count(*) over (order by d desc nulls first range between 1 preceding and current row) from t1",
    "select a, c, count(*) over (order by c range between 1 preceding and 1 following) from t1",
    "select a, b, sum(a) over (order by b groups between 2 preceding and 1 preceding) from t1",
    "select a, b, sum(a) over (order by b groups between 1 following and 2 following) from t1",
    "select a, b, sum(a) over (order by b range between 1 following and 2 following) from t1",
    "select a, b, sum(a) over (order by b range between 2 preceding and 1 preceding) from t1",
    "select a, sum(a) over (order by a rows between 2 following and 1 following) from t1",
    "select a, sum(a) over (order by a rows between 0 preceding and 0 following) from t1",
    "select a, sum(a) over (order by a rows between 1 following and unbounded following) from t1",
    "select a, b, sum(a) over (order by b rows between 1 preceding and 1 following exclude current row) from t1",
    "select a, b, sum(a) over (order by b groups between 1 preceding and 1 following exclude group) from t1",
    "select a, b, sum(a) over (order by b range between current row and unbounded following exclude ties) from t1",
    "select a, b, sum(a) over (partition by b order by a rows between unbounded preceding and unbounded following exclude current row) from t1",
    "select a, b, first_value(a) over (order by b rows between 1 preceding and 1 following exclude current row) from t1",
    "select a, b, nth_value(a, 2) over (order by b groups between 1 preceding and 1 following exclude ties) from t1",
    "select a, b, max(a) over (order by b rows between 1 preceding and 1 following exclude current row) from t1",
    "select a, b, count(*) over (order by b range between unbounded preceding and current row exclude current row) from t1",
    "select a, sum(a) over (order by a rows between ? preceding and current row) from t1",
    "select a, sum(a) over (order by a rows between a preceding and current row) from t1",
    "select a, sum(a) over (order by a rows between -1 preceding and current row) from t1",
    "select a, sum(a) over (order by a rows between 1.5 preceding and current row) from t1",
    "select a, sum(a) over (order by d range between -1 preceding and current row) from t1",
    "select a, sum(a) over (order by d range between 'x' preceding and current row) from t1",
    "select a, sum(a) over w2 from t1 window w1 as (partition by b), w2 as (w1 order by a)",
    "select a, sum(a) over w from t1 window w as (partition by b), w as (order by a)",
    "select a, row_number() over (order by sum(a)) from t1",
    "select a, ntile(a) over (order by a) from t1",
    "select a, ntile(-1) over (order by a) from t1",
    "select a, nth_value(a, 1.5) over (order by a) from t1",
    "select a, nth_value(a, '2') over (order by a) from t1",
    "select a, nth_value(a, b) over (order by a) from t1",
    "select a, lag(a, b) over (order by a) from t1",
    "select a, lead(a, b, 'def') over (order by a) from t1",
    "select a, lead(a, -1) over (order by a) from t1",
    "select a, lag(a, 1.5) over (order by a) from t1",
    "select * from (select a, row_number() over (order by a desc) rn from t1) where rn < 4",
    "select * from (select a, b, row_number() over (partition by b order by a) rn from t1) where b = 2",
    "select * from (select a, b, row_number() over (partition by b order by a) rn from t1) where a > 3",
    "select x, (select count(*) from t2 where y < t.y) c, row_number() over (order by y) from t2 t",
    "with w as (select a, sum(a) over (order by a) s from t1) select * from w where s > 10",
    "select t1.a, t2.x, row_number() over (order by t1.a, t2.y) from t1 join t2 on t1.a = t2.y",
    "select t1.a, t2.x, count(*) over (partition by t2.x) from t1 left join t2 on t1.a = t2.y order by 1",
    "select a, row_number() over (order by a) from t1 union all select y, rank() over (order by x) from t2",
    "select a, row_number() over (order by a) from t1 union select y, 1 from t2 order by 1",
    "select b, count(*) c, rank() over (order by count(*) desc) from t1 group by b having count(*) > 1",
    "select b, sum(a) over (order by b) from t1 group by b",
    "select b, max(a), lag(max(a)) over (order by b) from t1 group by b",
    "select a, (select sum(y) over () from t2 limit 1) from t1",
    "select a, row_number() over (order by a) * 10, row_number() over (order by a) + 1 from t1",
    "select a, sum(a) over (order by a) - sum(a) over (order by a rows unbounded preceding) from t1",
    "select a, row_number() over win, rank() over win from t1 window win as (order by b)",
    "select a, sum(a) over (order by c collate nocase) from t1",
    "select c, min(c) over (order by a rows 2 preceding), max(c collate nocase) over (order by a rows 2 preceding) from t1",
    "select a, group_concat(c, '-') over (order by a rows between 1 preceding and 1 following) from t1",
    "select a, json_group_object(c, a) over (order by a rows between 1 preceding and current row) from t1",
    "select a, count() over (order by a groups 1 preceding) from t1",
    "select a, percent_rank() over (partition by b order by a), cume_dist() over (partition by b order by a) from t1",
    "select a, sum(a) over (partition by b order by a), sum(a) over (partition by c order by a) from t1",
    "select a, sum(a) over (order by a) as s from t1 order by s desc limit 2",
    "select distinct sum(b) over () from t1",
    "select a, sum(a) over () from t1 order by a desc",
    "select a, last_value(a) over (order by b range between current row and 1 following) from t1",
    "select a, first_value(c) over (partition by b order by a rows between 1 following and 2 following) from t1",
    "select a, nth_value(c, 2) over (order by a rows between 2 preceding and 1 following) from t1",
    "select p, q, row_number() over (partition by p order by q) from t3",
    "select p, q, rank() over (order by p) from t3",
    "select p, count(*) over (partition by p) from t3",
    "select q, sum(q) over (order by q range between 1 preceding and 1 following) from t3",
    "select p, group_concat(r, '|') over (order by q, p rows between unbounded preceding and current row) from t3",
    "select x, y, avg(y) over (partition by x) from t2 where y > 1",
    "select x, sum(y) over (order by x groups between current row and 1 following exclude current row) from t2",
    "select x, y, lead(y, 1, 0) over (partition by x order by y) - y from t2",
    "select x, max(y) over (order by y rows between 1 preceding and 1 following) from t2 where x <> 'c'",
    "select row_number() over (), rank() over (), dense_rank() over () from t2",
    "select count(*) over (), sum(y) over () from t2",
    "select x, cume_dist() over (order by x), percent_rank() over (order by x) from t2",
    "select x, ntile(2) over (partition by x order by y) from t2",
    "select x, y, first_value(y) over (partition by x order by y desc), last_value(y) over (partition by x order by y desc rows between unbounded preceding and unbounded following) from t2",
    "select a, sum(a) over (order by a rows between 1 preceding and 1 following) from t1 where a % 2 = 0",
    "select a, b, row_number() over (partition by b order by a desc) from t1 order by b, a",
    "insert into e select row_number() over (order by a desc) from t1",
    "insert into e select sum(y) over (partition by x) from t2",
    "select k, count(*) over (partition by k) from e order by k",
    "select k, sum(k) over (order by k rows between 2 preceding and 2 following) from e",
    "select a, (select row_number() over (order by y) from t2 limit 1) from t1",
    "select a, (select sum(y) over (order by y rows 1 preceding) from t2 where y > t1.a limit 1) from t1",
    "select a, (select count(*) from t2 where y < t1.a) c, rank() over (order by a) from t1",
    "select a, exists(select 1 from t2 where y = t1.a) e, row_number() over (order by a) from t1",
    "select * from t1 where a in (select row_number() over (order by y) from t2)",
    "select * from t1 where a = (select max(rn) from (select row_number() over () rn from t2))",
    "with c as (select x, y, row_number() over (partition by x order by y) rn from t2) select * from c where rn = 1",
    "with recursive r(n) as (select 1 union all select n+1 from r where n < 5) select n, sum(n) over (order by n) from r",
    "select * from (select x, sum(y) over (partition by x) s from t2) where x = 'a'",
    "select * from (select x, sum(y) over (order by y) s from t2) where s > 5",
    "select s.x, s.rn, t1.c from (select x, y, row_number() over (order by y) rn from t2) s join t1 on t1.a = s.rn",
    "select a, row_number() over (order by a) from t1 where a > (select avg(y) from t2)",
    "select x, y, sum(y) over (partition by x order by y) from t2 where y is not null order by x desc, y",
    "select a, median(d) over (order by a) from t1",
    "select a, median(d) over (partition by b) from t1",
    "select a, sum(a) over (order by a) from (select a from t1 order by a desc limit 5)",
    "select a, b, sum(a) over (partition by b) from t1 group by a, b having sum(a) > 2",
    "select count(*) over () from t1 group by b",
    "select b, count(*) over () from t1 group by b order by 1",
    "select a, row_number() over (order by a) rn from t1 order by rn desc limit 2",
    "select row_number() over (order by a) from t1 order by 1 limit 1 offset 3",
    "select a, row_number() over (order by a nulls last), row_number() over (order by d nulls first) from t1",
    "select a, dense_rank() over (order by d desc nulls last) from t1",
    "select a from t1 order by sum(a) over (partition by b), a",
    "select a, b, max(b) over (order by a), min(b) over (order by a) from t1",
    "select x, sum(y) over (order by x range between unbounded preceding and unbounded following) from t2",
    "select a, row_number() over (order by a) from t1 where 0",
    "select a, count(*) over () from t1 limit 0",
    "select json_group_array(a) over (order by a desc rows between current row and 1 following) from t1",
    "select c, string_agg(c, ';') over (order by a rows 1 preceding) from t1",
    "select a, total(a) over (order by a range current row) from t1",
    "select a, sum(a) over (order by a groups between unbounded preceding and current row exclude group) from t1",
    "select a, b, last_value(a) over (partition by b order by a range between unbounded preceding and unbounded following exclude current row) from t1",
];

/// Statements run on the VM, the legacy engine and the oracle.
const QUERIES: &[&str] = &[
    "select a, row_number() over (order by a) from t1",
    "select a, b, row_number() over (partition by b order by a) from t1",
    "select a, rank() over (order by b), dense_rank() over (order by b) from t1",
    "select a, b, percent_rank() over (order by b), cume_dist() over (order by b) from t1",
    "select a, ntile(3) over (order by a) from t1",
    "select a, ntile(4) over (partition by b order by a) from t1",
    "select a, sum(a) over (order by a) from t1",
    "select a, sum(a) over () from t1",
    "select a, sum(a) over (partition by b) from t1",
    "select a, count(*) over (order by b) from t1",
    "select a, sum(a) over (order by a rows between 1 preceding and 1 following) from t1",
    "select a, sum(a) over (order by a rows between 2 preceding and current row) from t1",
    "select a, sum(a) over (order by a rows between current row and 2 following) from t1",
    "select a, sum(a) over (order by a rows between 1 following and 3 following) from t1",
    "select a, sum(a) over (order by a rows between 3 preceding and 1 preceding) from t1",
    "select a, sum(a) over (order by a rows between unbounded preceding and 1 preceding) from t1",
    "select a, sum(a) over (order by a rows between 2 following and unbounded following) from t1",
    "select a, sum(a) over (order by a rows between current row and unbounded following) from t1",
    "select a, b, sum(a) over (order by b range between 1 preceding and 1 following) from t1",
    "select a, b, sum(a) over (order by b range between current row and 1 following) from t1",
    "select a, b, sum(a) over (order by b desc range between 1 preceding and current row) from t1",
    "select a, b, sum(a) over (order by b groups between 1 preceding and 1 following) from t1",
    "select a, b, sum(a) over (order by b groups between current row and unbounded following) from t1",
    "select a, b, sum(a) over (order by b rows between unbounded preceding and unbounded following exclude current row) from t1",
    "select a, b, sum(a) over (order by b range between unbounded preceding and current row exclude group) from t1",
    "select a, b, sum(a) over (order by b range between unbounded preceding and current row exclude ties) from t1",
    "select a, b, group_concat(c) over (partition by b order by a) from t1",
    "select a, max(a) over (order by a rows between 2 preceding and current row) from t1",
    "select a, min(d) over (order by a rows between 1 preceding and 1 following) from t1",
    "select a, max(d) over (partition by b) from t1",
    "select a, first_value(c) over (order by a) from t1",
    "select a, last_value(c) over (order by a rows between current row and 2 following) from t1",
    "select a, nth_value(c, 2) over (order by a) from t1",
    "select a, nth_value(c, 3) over (partition by b order by a rows between unbounded preceding and unbounded following) from t1",
    "select a, lead(a) over (order by a), lag(a) over (order by a) from t1",
    "select a, lead(a, 2, -1) over (order by a), lag(c, 2, 'x') over (partition by b order by a) from t1",
    "select a, avg(d) over (order by a rows 2 preceding) from t1",
    "select a, total(d) over (partition by b order by a) from t1",
    "select row_number() over () from t1",
    "select x, sum(y) over w from t2 window w as (partition by x order by y)",
    "select x, sum(y) over (w rows between 1 preceding and current row) from t2 window w as (order by y)",
    "select x, y, row_number() over (order by y) from t2 order by x",
    "select x, y, row_number() over (order by y) as rn from t2 order by rn desc",
    "select b, sum(a), row_number() over (order by sum(a)) from t1 group by b",
    "select b, count(*), sum(count(*)) over () from t1 group by b",
    "select a, sum(a) filter (where a > 3) over (order by a) from t1",
    "select a, count(c) over (order by a range between 2 preceding and 2 following) from t1",
    "select a from t1 order by row_number() over (order by a desc)",
    "select a, row_number() over (order by a) from t1 limit 3",
    "select a, row_number() over (order by a) from t1 limit 3 offset 2",
    "select distinct b, count(*) over (partition by b) from t1",
    "select a, json_group_array(a) over (order by a rows between 1 preceding and current row) from t1",
    "select a, sum(a) over (order by a), sum(a) over (order by a desc) from t1",
    "select a, row_number() over (order by a), rank() over (order by b) from t1",
    "select k, row_number() over () from e",
    "select a, ntile(0) over () from t1",
    "select a, nth_value(a, 0) over () from t1",
    "select a, sum(a) over (rows between -1 preceding and current row) from t1",
    "select x, string_agg(x, ',') over (order by y rows between unbounded preceding and current row) from t2",
    "select a, b, sum(a) over (partition by b order by a range between unbounded preceding and unbounded following) from t1",
    "select a, d, sum(a) over (order by d range between 2 preceding and 2 following) from t1",
    "select a, d, sum(a) over (order by d desc range between 1.5 preceding and 0.5 following) from t1",
    "select a, d, count(*) over (order by d nulls last range between 1 preceding and 1 following) from t1",
    "select a, d, count(*) over (order by d desc nulls first range between 1 preceding and current row) from t1",
    "select a, c, count(*) over (order by c range between 1 preceding and 1 following) from t1",
    "select a, b, sum(a) over (order by b groups between 2 preceding and 1 preceding) from t1",
    "select a, b, sum(a) over (order by b groups between 1 following and 2 following) from t1",
    "select a, b, sum(a) over (order by b range between 1 following and 2 following) from t1",
    "select a, b, sum(a) over (order by b range between 2 preceding and 1 preceding) from t1",
    "select a, sum(a) over (order by a rows between 2 following and 1 following) from t1",
    "select a, sum(a) over (order by a rows between 0 preceding and 0 following) from t1",
    "select a, sum(a) over (order by a rows between 1 following and unbounded following) from t1",
    "select a, b, sum(a) over (order by b rows between 1 preceding and 1 following exclude current row) from t1",
    "select a, b, sum(a) over (order by b groups between 1 preceding and 1 following exclude group) from t1",
    "select a, b, sum(a) over (order by b range between current row and unbounded following exclude ties) from t1",
    "select a, b, sum(a) over (partition by b order by a rows between unbounded preceding and unbounded following exclude current row) from t1",
    "select a, b, sum(a) over (order by b rows between 1 preceding and 1 following exclude no others) from t1",
    "select a, b, first_value(a) over (order by b rows between 1 preceding and 1 following exclude current row) from t1",
    "select a, b, nth_value(a, 2) over (order by b groups between 1 preceding and 1 following exclude ties) from t1",
    "select a, b, max(a) over (order by b rows between 1 preceding and 1 following exclude current row) from t1",
    "select a, b, count(*) over (order by b range between unbounded preceding and current row exclude current row) from t1",
    "select a, sum(a) over (order by a rows between ? preceding and current row) from t1",
    "select a, sum(a) over (order by a rows between a preceding and current row) from t1",
    "select a, sum(a) over (order by a rows between -1 preceding and current row) from t1",
    "select a, sum(a) over (order by a rows between 1.5 preceding and current row) from t1",
    "select a, sum(a) over (order by d range between -1 preceding and current row) from t1",
    "select a, sum(a) over (order by d range between 'x' preceding and current row) from t1",
    "select a, sum(a) over w2 from t1 window w1 as (partition by b), w2 as (w1 order by a)",
    "select a, sum(a) over w from t1 window w as (partition by b), w as (order by a)",
    "select a, row_number() over (order by sum(a)) from t1",
    "select a, ntile(a) over (order by a) from t1",
    "select a, ntile(-1) over (order by a) from t1",
    "select a, nth_value(a, 1.5) over (order by a) from t1",
    "select a, nth_value(a, '2') over (order by a) from t1",
    "select a, nth_value(a, b) over (order by a) from t1",
    "select a, lag(a, b) over (order by a) from t1",
    "select a, lead(a, b, 'def') over (order by a) from t1",
    "select a, lead(a, -1) over (order by a) from t1",
    "select a, lag(a, 1.5) over (order by a) from t1",
    "select * from (select a, row_number() over (order by a desc) rn from t1) where rn < 4",
    "select * from (select a, b, row_number() over (partition by b order by a) rn from t1) where b = 2",
    "select * from (select a, b, row_number() over (partition by b order by a) rn from t1) where a > 3",
    "select x, (select count(*) from t2 where y < t.y) c, row_number() over (order by y) from t2 t",
    "with w as (select a, sum(a) over (order by a) s from t1) select * from w where s > 10",
    "select t1.a, t2.x, row_number() over (order by t1.a, t2.y) from t1 join t2 on t1.a = t2.y",
    "select t1.a, t2.x, count(*) over (partition by t2.x) from t1 left join t2 on t1.a = t2.y order by 1",
    "select a, row_number() over (order by a) from t1 union all select y, rank() over (order by x) from t2",
    "select a, row_number() over (order by a) from t1 union select y, 1 from t2 order by 1",
    "select b, count(*) c, rank() over (order by count(*) desc) from t1 group by b having count(*) > 1",
    "select b, sum(a) over (order by b) from t1 group by b",
    "select b, max(a), lag(max(a)) over (order by b) from t1 group by b",
    "select a, (select sum(y) over () from t2 limit 1) from t1",
    "select a, row_number() over (order by a) * 10, row_number() over (order by a) + 1 from t1",
    "select a, sum(a) over (order by a) - sum(a) over (order by a rows unbounded preceding) from t1",
    "select a, row_number() over win, rank() over win from t1 window win as (order by b)",
    "select a, sum(a) over (order by c collate nocase) from t1",
    "select c, min(c) over (order by a rows 2 preceding), max(c collate nocase) over (order by a rows 2 preceding) from t1",
    "select a, group_concat(c, '-') over (order by a rows between 1 preceding and 1 following) from t1",
    "select a, json_group_object(c, a) over (order by a rows between 1 preceding and current row) from t1",
    "select a, count() over (order by a groups 1 preceding) from t1",
    "select a, percent_rank() over (partition by b order by a), cume_dist() over (partition by b order by a) from t1",
    "select a, sum(a) over (partition by b order by a), sum(a) over (partition by c order by a) from t1",
    "select a, sum(a) over (order by a) as s from t1 order by s desc limit 2",
    "select distinct sum(b) over () from t1",
    "select a, sum(a) over () from t1 order by a desc",
    "select a, last_value(a) over (order by b range between current row and 1 following) from t1",
    "select a, first_value(c) over (partition by b order by a rows between 1 following and 2 following) from t1",
    "select a, nth_value(c, 2) over (order by a rows between 2 preceding and 1 following) from t1",
    "select p, q, row_number() over (partition by p order by q) from t3",
    "select p, q, rank() over (order by p) from t3",
    "select p, count(*) over (partition by p) from t3",
    "select q, sum(q) over (order by q range between 1 preceding and 1 following) from t3",
    "select p, group_concat(r, '|') over (order by q, p rows between unbounded preceding and current row) from t3",
    "select x, y, avg(y) over (partition by x) from t2 where y > 1",
    "select x, sum(y) over (order by x groups between current row and 1 following exclude current row) from t2",
    "select x, y, lead(y, 1, 0) over (partition by x order by y) - y from t2",
    "select x, max(y) over (order by y rows between 1 preceding and 1 following) from t2 where x <> 'c'",
    "select row_number() over (), rank() over (), dense_rank() over () from t2",
    "select count(*) over (), sum(y) over () from t2",
    "select x, cume_dist() over (order by x), percent_rank() over (order by x) from t2",
    "select x, ntile(2) over (partition by x order by y) from t2",
    "select x, y, first_value(y) over (partition by x order by y desc), last_value(y) over (partition by x order by y desc rows between unbounded preceding and unbounded following) from t2",
    "select a, sum(a) over (order by a rows between 1 preceding and 1 following) from t1 where a % 2 = 0",
    "select a, b, row_number() over (partition by b order by a desc) from t1 order by b, a",
    "insert into e select row_number() over (order by a desc) from t1",
    "insert into e select sum(y) over (partition by x) from t2",
    "select k, count(*) over (partition by k) from e order by k",
    "select k, sum(k) over (order by k rows between 2 preceding and 2 following) from e",
    "select a, (select row_number() over (order by y) from t2 limit 1) from t1",
    "select a, (select sum(y) over (order by y rows 1 preceding) from t2 where y > t1.a limit 1) from t1",
    "select a, (select count(*) from t2 where y < t1.a) c, rank() over (order by a) from t1",
    "select a, exists(select 1 from t2 where y = t1.a) e, row_number() over (order by a) from t1",
    "select * from t1 where a in (select row_number() over (order by y) from t2)",
    "select * from t1 where a = (select max(rn) from (select row_number() over () rn from t2))",
    "with c as (select x, y, row_number() over (partition by x order by y) rn from t2) select * from c where rn = 1",
    "with recursive r(n) as (select 1 union all select n+1 from r where n < 5) select n, sum(n) over (order by n) from r",
    "select * from (select x, sum(y) over (partition by x) s from t2) where x = 'a'",
    "select * from (select x, sum(y) over (order by y) s from t2) where s > 5",
    "select s.x, s.rn, t1.c from (select x, y, row_number() over (order by y) rn from t2) s join t1 on t1.a = s.rn",
    "select a, row_number() over (order by a) from t1 where a > (select avg(y) from t2)",
    "select x, y, sum(y) over (partition by x order by y) from t2 where y is not null order by x desc, y",
    "select a, median(d) over (order by a) from t1",
    "select a, median(d) over (partition by b) from t1",
    "select a, sum(a) over (order by a) from (select a from t1 order by a desc limit 5)",
    "select a, b, sum(a) over (partition by b) from t1 group by a, b having sum(a) > 2",
    "select count(*) over () from t1 group by b",
    "select b, count(*) over () from t1 group by b order by 1",
    "select a, row_number() over (order by a) rn from t1 order by rn desc limit 2",
    "select row_number() over (order by a) from t1 order by 1 limit 1 offset 3",
    "select a, row_number() over (order by a nulls last), row_number() over (order by d nulls first) from t1",
    "select a, dense_rank() over (order by d desc nulls last) from t1",
    "select a from t1 order by sum(a) over (partition by b), a",
    "select a, b, max(b) over (order by a), min(b) over (order by a) from t1",
    "select x, sum(y) over (order by x range between unbounded preceding and unbounded following) from t2",
    "select a, row_number() over (order by a) from t1 where 0",
    "select a, count(*) over () from t1 limit 0",
    "select json_group_array(a) over (order by a desc rows between current row and 1 following) from t1",
    "select c, string_agg(c, ';') over (order by a rows 1 preceding) from t1",
    "select a, total(a) over (order by a range current row) from t1",
    "select a, sum(a) over (order by a groups between unbounded preceding and current row exclude group) from t1",
    "select a, b, last_value(a) over (partition by b order by a range between unbounded preceding and unbounded following exclude current row) from t1",
];

/// Rows loaded before the queries run.
const DATA: &[&str] = &[
    "insert into t1 values(1,1,'one',1.5),(2,1,'two',2.5),(3,2,'three',null),(4,2,'four',4.5),(5,2,'five',-1),(6,3,'six',6),(7,null,'seven',7),(8,3,null,8),(9,1,'nine',9),(10,2,'ten',10.25)",
    "insert into t2 values('a',1),('b',2),('a',3),('c',null),('b',5),('a',6)",
    "insert into t3 values('x',1,1),('X',2,'2'),('y',2,3.5),('Y',null,x'4142'),('z',5,null),('x',1,7)",
];

/// Tables dumped after the run.
const TABLES: &[&str] = &["t1", "t2", "e", "t3"];

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

fn tmpdb(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "graphite-vm-window-{}-{tag}.db",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&p);
    p
}

fn create_db(path: &Path) {
    let st = Command::new("sqlite3")
        .arg(path)
        .arg(SCHEMA.join(";\n"))
        .status()
        .unwrap();
    assert!(st.success());
}

fn oracle(db: &Path, sql: &str) -> String {
    let out = Command::new("sqlite3")
        .arg("-cmd")
        .arg(".explain off")
        .arg("-list")
        .arg(db)
        .arg(format!("EXPLAIN {sql}"))
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}

fn graphite(db: &Path, sql: &str) -> String {
    let conn = Connection::open(db.to_str().unwrap()).unwrap();
    let r = match conn.query(&format!("EXPLAIN {sql}")) {
        Ok(r) => r,
        Err(e) => return format!("error: {e}"),
    };
    let field = |v: &Value| match v {
        Value::Null => String::new(),
        Value::Integer(i) => i.to_string(),
        Value::Real(r) => r.to_string(),
        Value::Text(t) => String::from_utf8_lossy(t.as_bytes()).into_owned(),
        Value::Blob(b) => String::from_utf8_lossy(b).into_owned(),
    };
    // The CLI shows control characters as `^X`.
    let caret = |s: String| {
        s.chars()
            .flat_map(|c| {
                if (c as u32) < 0x20 && c != '\n' && c != '\t' {
                    vec!['^', char::from(c as u8 + 0x40)]
                } else {
                    vec![c]
                }
            })
            .collect::<String>()
    };
    r.rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|v| caret(field(v)))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `.mode quote` rendering of a value.
fn quote(v: &Value) -> String {
    match v {
        Value::Null => "NULL".into(),
        Value::Integer(i) => i.to_string(),
        Value::Real(r) => graphitesql::util::fpdecode::quote_real(*r),
        Value::Text(t) => format!(
            "'{}'",
            String::from_utf8_lossy(t.as_bytes()).replace('\'', "''")
        ),
        Value::Blob(b) => {
            let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
            format!("x'{hex}'")
        }
    }
}

/// Outcome of a statement: rows (queries) or `ok`, or `error`.
fn oracle_run(db: &Path, sql: &str) -> String {
    let out = Command::new("sqlite3")
        .arg("-cmd")
        .arg(".mode quote")
        .arg(db)
        .arg(sql)
        .output()
        .unwrap();
    if !out.status.success() || !out.stderr.is_empty() {
        return "error".into();
    }
    let s = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
    if s.is_empty() { "ok".into() } else { s }
}

fn graphite_query(conn: &Connection, sql: &str) -> (String, Option<(i32, String)>) {
    match conn.query(sql) {
        Ok(r) => {
            let s = r
                .rows
                .iter()
                .map(|row| row.iter().map(quote).collect::<Vec<_>>().join(","))
                .collect::<Vec<_>>()
                .join("\n");
            (if s.is_empty() { "ok".into() } else { s }, None)
        }
        Err(e) => ("error".into(), Some((e.extended_code(), e.to_string()))),
    }
}

fn graphite_dump(conn: &Connection) -> String {
    TABLES
        .iter()
        .map(|t| {
            let (rows, _) = graphite_query(conn, &format!("select rowid, * from {t}"));
            let rows = if rows == "ok" { String::new() } else { rows };
            format!("{t}:\n{rows}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn oracle_dump(db: &Path) -> String {
    TABLES
        .iter()
        .map(|t| {
            let rows = oracle_run(db, &format!("select rowid, * from {t}"));
            let rows = if rows == "ok" { String::new() } else { rows };
            format!("{t}:\n{rows}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn explain_matches_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let db = tmpdb("corpus");
    create_db(&db);
    let mut failures = Vec::new();
    let conn = Connection::open(db.to_str().unwrap()).unwrap();
    for sql in CORPUS {
        if !conn.vm_compiles(sql) {
            failures.push(format!("--- {sql}\nVM does not compile it"));
            continue;
        }
        let want = oracle(&db, sql);
        let got = graphite(&db, sql);
        if want != got {
            failures.push(format!(
                "--- {sql}\n=== sqlite3:\n{want}\n=== graphite:\n{got}\n"
            ));
        }
    }
    drop(conn);
    let _ = std::fs::remove_file(&db);
    assert!(
        failures.is_empty(),
        "{} of {} statements differ:\n{}",
        failures.len(),
        CORPUS.len(),
        failures.join("\n")
    );
}

#[test]
fn results_match_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let (odb, vdb, ldb) = (tmpdb("oracle"), tmpdb("vm"), tmpdb("legacy"));
    let mut vm = Connection::create(vdb.to_str().unwrap()).unwrap();
    let mut legacy = Connection::create(ldb.to_str().unwrap()).unwrap();
    vm.set_use_vm(true);
    legacy.set_use_vm(false);
    for sql in SCHEMA.iter().chain(DATA) {
        assert_eq!(oracle_run(&odb, sql), "ok", "{sql}");
        vm.execute(sql).unwrap();
        legacy.execute(sql).unwrap();
    }
    let mut failures = Vec::new();
    let mut legacy_diffs = 0;
    for sql in QUERIES {
        if !vm.vm_compiles(sql) {
            failures.push(format!("--- {sql}\nVM does not compile it"));
        }
        let want = oracle_run(&odb, sql);
        let (got_vm, err_vm, got_legacy) = if sql.starts_with("insert") {
            // DML: run through execute().
            let v = vm.execute(sql);
            let l = legacy.execute(sql);
            let err_vm = v.as_ref().err().map(|e| (e.extended_code(), e.to_string()));
            let s = |r: &graphitesql::Result<usize>| if r.is_ok() { "ok" } else { "error" };
            (s(&v).to_string(), err_vm, s(&l).to_string())
        } else {
            let (got_vm, err_vm) = graphite_query(&vm, sql);
            let (got_legacy, _) = graphite_query(&legacy, sql);
            (got_vm, err_vm, got_legacy)
        };
        if want != got_vm {
            failures.push(format!(
                "--- {sql}\nsqlite3: {want}\nvm:      {got_vm} {err_vm:?}"
            ));
        }
        if got_legacy != want {
            // The legacy engine is being retired: its divergences are
            // reported, not enforced.
            legacy_diffs += 1;
            eprintln!("legacy differs from sqlite3 on: {sql}");
        }
    }
    let (dv, dor) = (graphite_dump(&vm), oracle_dump(&odb));
    if dv != dor {
        failures.push(format!("table contents:\nsqlite3:\n{dor}\nvm:\n{dv}"));
    }
    drop(vm);
    let ic = oracle_run(&vdb, "pragma integrity_check");
    if ic != "'ok'" {
        failures.push(format!("integrity_check of the VM database: {ic}"));
    }
    for p in [&odb, &vdb, &ldb] {
        let _ = std::fs::remove_file(p);
    }
    assert!(
        failures.is_empty(),
        "{} failures of {} queries:\n{}",
        failures.len(),
        QUERIES.len(),
        failures.join("\n")
    );
    eprintln!(
        "{} queries match sqlite3 on the VM ({legacy_diffs} legacy divergences)",
        QUERIES.len()
    );
}
