//! Subtype propagation, differentially against the `sqlite3` CLI: the JSON
//! subtype a function gives its result (`sqlite3_result_subtype`) and how
//! it travels — `->` vs `->>`, `json_extract` of a container or a scalar,
//! `json_quote` and the constructors of a subtyped argument, nested calls,
//! `nullif` / `min` / `max` / `coalesce` (which return an argument with
//! `sqlite3_result_value`), aggregates, window functions, subqueries, CTEs,
//! views, record storage, index expressions, triggers and RETURNING.

#![cfg(feature = "std")]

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

const SCRIPT: &str = r#"
.mode list
select 1, subtype(json('[1]')), subtype(json_extract('{"a":[1]}','$.a')), subtype(json_extract('{"a":1}','$.a')), subtype(json_extract('{"a":1}','$.a','$.a'));
select 2, subtype('{"a":[1]}' -> '$.a'), subtype('{"a":1}' -> '$.a'), subtype('{"a":[1]}' ->> '$.a'), subtype('{"a":1}' -> '$.b');
select 3, json_quote(json_extract('{"a":[1]}','$.a')), json_quote(json_extract('{"a":"x"}','$.a')), json_quote('[1]'), json_quote(json('[1]'));
select 4, json_array(json_extract('{"a":[1,2]}','$.a'), json_extract('{"a":"s"}','$.a'), '{"x":1}' -> '$.x', '{"x":[1]}' ->> '$.x');
select 5, subtype(json_remove('[1]', NULL)), subtype(json_set('[1]', '$[0]', 2)), subtype(jsonb('[1]')), subtype(jsonb_extract('[1,[2]]','$[1]')), subtype(jsonb_extract('[1,[2]]','$[1]','$[0]'));
select 6, subtype(json_quote(NULL)), subtype(json_array()), subtype(jsonb_array(1)), subtype(json_object('a',1)), subtype(json_patch('{}','{}'));
select 7, subtype(nullif(json('[1]'), 2)), subtype(max(json('[1]'), json('[2]'))), subtype(min(json('[1]'), 'z')), subtype(coalesce(json('[1]'), 1)), subtype(ifnull(json('[1]'),1));
create table t(a, b);
insert into t values ('[1]', '{"k":[1,2]}'), ('[2]', '{"k":3}');
select 8, json_array(a, json(a), b -> '$.k', b ->> '$.k') from t;
select 9, json_group_array(json(a)), json_group_array(a), json_group_array(b -> '$.k'), subtype(json_group_array(a)), subtype(jsonb_group_array(a)) from t;
select 10, json_group_object('x', json(a)), json_object('z', json_group_array(json(a))) from t;
select 11, subtype(max(json(a))), json_array(max(json(a))), json_array(min(b -> '$.k')) from t;
select 12, json_array(first_value(json(a)) over (), lag(json(a)) over (order by a), nth_value(json(a),1) over ()) from t;
select 13, json_array(x) from (select json(a) x from t);
select 14, json_array(x) from (select json(a) x from t order by 1);
select 15, json_array(x) from (select distinct json(a) x from t);
with c(x) as (select json('[9]')) select 16, json_array(x) from c;
with c(x) as materialized (select json('[9]')) select 17, json_array(x) from c;
select 18, json_array((select json('[1]')));
select 19, json_array(case when 1 then json('[1]') else 2 end), json_array(iif(1, json('[1]'), 2));
select 20, json_array(json('[1]') collate nocase), json_array(+json('[1]')), json_array(json('[1]') || '');
create table u(j);
insert into u select json_array(json(a)) from t;
select 21, json_array(j), subtype(j) from u;
create table log(x);
create trigger tr after insert on t begin insert into log values(json_array(json(new.a), new.b -> '$.k')); end;
insert into t values ('[3]', '{"k":{"z":1}}') returning json_array(json(a), b -> '$.k'), subtype(json(a));
select 22, * from log;
select 23, json_array(value), subtype(value) from json_each('[[1],2,{"a":1}]');
select 24, json_array(json_extract(json_array(json_extract('{"a":[1]}','$.a')),'$[0]'));
select 25, subtype(json_extract('[1]', '$', '$')), json_insert('{}','$.a',json_extract('{"a":[1]}','$.a')), json_set('{}','$.a','[1]');
select 26, json_array(likely(json('[1]'))), json_array(unlikely(json('[1]')));
select 27, json_array(json_extract(b,'$.k')) from t order by a;
select 28, a, json_array(json_extract(b,'$.k')) from t where json_extract(b,'$.k') is not null group by a;
select 29, json_array(x), subtype(x) from (select max(json(a)) x from t group by b);
select 30, subtype(json_extract('{"a":null}','$.a')), subtype(json_extract('[1]',NULL)), subtype(json('null'));
select 31, json_object('a', json_object('b', 1)), json_array(json_array(1), json_object('c',json_quote('x')));
select 32, json_array(json_group_array(a) over (order by a)) from t;
select 33, json_array(v) from (select column1 v from (values (json('[1]')), (json('[2]'))));
select 34, json_array(x) from (select json(a) x from t union all select json('[0]'));
select 35, json_array(x) from (select json(a) x from t limit 1);
select 36, json_quote(json_quote('x')), json_quote(json_array(1)), subtype(json_quote(1));
select 37, typeof(nullif(json('[1]'), '[1]')), subtype(nullif(json('[1]'), '[1]'));
select 38, json_array(max(json(a)) over ()), json_array(min(json(a)) over (order by a)), subtype(max(json(a)) over ()) from t;
select 39, json_array(max(json(a))), subtype(max(json(a))), json_array(min(json(a))) from t group by b;
select 40, json_array(max(json(a))) from t group by a having count(*) > 0 order by 1;
select 41, json_array(max(json(a)), count(distinct a)) from t;
select 42, json_array(max(distinct json(a))) from t;
select 43, json_array(json_group_array(json(a)) filter (where a > '[1]')) from t;
select 44, json_array(x), subtype(x) from (select max(json(a)) x from t);
select 45, json_array(total(1), group_concat(json(a))), subtype(group_concat(json(a))) from t;
select 46, json_array(sum(json('1'))), subtype(json_array_length(json('[1]')));
select 47, quote(json_array(1)), quote(subtype(json_array(1))), length(json_set('[1]','$[0]',json_extract('[[2]]','$[0]')));
select 48, json_array(abs(json('1'))), json_array(lower(json('[1]'))), json_array(cast(json('[1]') as text)), json_array(json('[1]') COLLATE binary);
create view vv as select json(a) x, b -> '$.k' y from t;
select 49, json_array(x, y) from vv;
select 50, json_array((select x from vv limit 1)), json_array((select max(x) from vv));
select 51, json_array(x) from t, (select json('[7]') x) where a = '[1]';
create index tk on t(json_extract(b, '$.k'));
select 52, json_array(json_extract(b, '$.k')) from t where json_extract(b, '$.k') is not null order by json_extract(b, '$.k');
select 53, json_array(j.value), j.type from t, json_each(t.b) j order by 2;
select 54, json_array(value), subtype(value), json_array(atom) from json_tree('{"a":[1,{"b":2}]}');
update t set a = a returning json_array(json(a)), json_array(b -> '$.k'), subtype(b -> '$.k');
delete from t where a = '[3]' returning json_object('a', json(a), 'k', b -> 'k');
create table w(x);
insert into w select b -> '$.k' from t returning json_array(x), subtype(x);
select 55, json_array(x), typeof(x) from w;
select 56, json_array(nullif(json('[1]'), 1)), json_array(nullif(1.5, json('[1]'))), json_array(max(1.5, json('[1]'))), json_array(min(2, json('[1]'), 'x'));
select 57, json_array(max(json('[1]'), json('[2]') collate nocase)), json_array(min(json('[1]'), NULL));
select 58, json_array(coalesce(NULL, json('[1]'))), json_array(ifnull(NULL, json('[1]')));
select 59, json_array(trim(json(' [1] '))), json_array(substr(json('[1,2]'), 1)), json_array(json_extract('[[1]]', '$[0]') || '');
select 60, json_insert('[]', '$[#]', json_quote(json('"s"'))), json_quote(json_quote(json('"s"'))), json_quote('[1]' -> '$'), json_quote('[1]' ->> '$');
select 61, json_array(case 1 when 1 then '{"a":[1]}' -> 'a' end), json_array(json_extract('{"a":[1]}', '$.a') collate rtrim);
select 62, json_array(jsonb_extract('[[1]]', '$[0]')), json_array(jsonb('[1]')), json_array(jsonb_array(1)), subtype(jsonb_object('a',1));
select 63, json_array(json_extract(x'0b', '$')), subtype(json_extract(jsonb('[[1]]'), '$[0]')), json_array(json_extract(jsonb('[[1]]'), '$[0]'));
select 64, json_array(json_extract('[1,[2]]', '$[1]', '$[0]')), json_array(jsonb_extract('[1,[2]]', '$[1]', '$[0]'));
select 65, json_group_array(x) from (select json_extract('[[1]]','$[0]') x union all select json('{}'));
select 66, json_group_array(value) from json_each('[[1],{"a":2},3,"s"]');
select 67, json_group_object(key, value) from json_each('{"a":[1],"b":{"c":2},"d":"e"}');
select 68, json_array(json_group_array(json('[1]')) over (rows between 1 preceding and current row)) from (select 1 union all select 2);
select 69, json_array(printf('%s', json('[1]'))), json_array(format('%s', json('[1]')));
-- The parse cache (JsonCache): one document read and edited by several
-- functions of a statement, across rows, with more documents than lines.
create table jc(id integer primary key, j);
insert into jc values (1, '{"a":[1,2],"b":{"c":3}}'), (2, '{"a":5}'), (3, '[1,2,3]'),
  (4, '{a:1, /* json5 */ b:[2,],}'), (5, '{"a":[1,2],"b":{"c":3}}'), (6, 'not json'),
  (7, '{"a":"x"}'), (8, '{"a":[1,2],"b":{"c":3}}');
select id, json_set(j, '$.a', 9), j -> 'a', json_extract(j, '$.a'), json_remove(j, '$.a'),
  j ->> 'a', json_insert(j, '$.z', j -> 'b'), json_type(j), json_patch(j, '{"a":null}'), j -> 'a'
  from jc where id <> 6 order by id;
select id, json_extract(j, '$.a') from jc order by id;
select id, json_valid(j), json_error_position(j), json(j) from jc where id between 3 and 5 order by id;
select a.id, b.id, json_extract(a.j, '$.a') = json_extract(b.j, '$.a') from jc a, jc b
  where a.id <> 6 and b.id <> 6 order by 1, 2;
"#;

#[test]
fn json_subtype_propagation_matches_sqlite3() {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let (s_out, s_err) = run("sqlite3", SCRIPT);
    let (g_out, g_err) = run(env!("CARGO_BIN_EXE_graphitesql"), SCRIPT);
    assert_eq!(
        String::from_utf8_lossy(&g_out),
        String::from_utf8_lossy(&s_out),
        "stdout differs"
    );
    assert_eq!(
        String::from_utf8_lossy(&g_err),
        String::from_utf8_lossy(&s_err),
        "stderr differs"
    );
    assert!(!s_out.is_empty());
}
