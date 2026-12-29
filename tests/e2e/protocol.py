"""Record/compare PostgreSQL v3 transcripts. Preserve binary payloads and ordering."""
import argparse
import difflib
import os
import sys
from pathlib import Path
from struct import pack
import pgclient


def z(s):
    return s.encode() + b'\0'


def vector(fmt, items):
    return pack('!H', len(items)) + b''.join(pack('!' + fmt, v) for v in items)


def parse(sql, name='', types=()):
    return b'P', z(name) + z(sql) + vector('I', types)


def bind(values=(), stmt='', portal='', formats=(), results=()):
    body = z(portal) + z(stmt) + vector('h', formats) + pack('!H', len(values))
    for value in values:
        body += pack('!i', -1) if value is None else pack('!i', len(value)) + value
    return b'B', body + vector('h', results)


def execute(portal='', limit=0):
    return b'E', z(portal) + pack('!i', limit)


def simple(sql):
    return b'Q', z(sql)


def together(*messages):
    """These messages in one piece, as drivers send the execution of a prepared statement."""
    return None, b''.join(kind + pack('!I', len(body) + 4) + body for kind, body in messages)


sync = b'S', b''
describe = b'D', b'S\0'
portal = b'D', b'P\0'
done = b'c', b''


WIRE_TYPES = ['int2', 'float4', 'bytea', 'uuid', 'inet', 'cidr', 'macaddr', 'macaddr8',
 'int4[]', 'text[]', 'numeric[]', 'date[]', 'jsonb[]', 'int4range',
 'int4multirange', 'int8range', 'int8multirange', 'numrange', 'nummultirange',
 'daterange', 'datemultirange', 'tsrange', 'tsmultirange', 'tstzrange',
 'tstzmultirange']
WIRE_VALUES = ['13', 'NaN', '\\x00ff', '12345678-9abc-4def-9123-456789abcdef',
 '2001:db8::1/64', '2001:db8::/32', '08:00:2b:01:02:04',
 '08:00:2b:01:02:03:04:06', '{1,NULL}', '{a,b,NULL}', '{1.0,3}', '{2000-01-02}',
 '{1,3}', '[-1,4)', '{[-1,4)}', '[3000000000,4000000000)',
 '{[3000000000,4000000000)}', '[-1.10,2.3)', '{[-1.10,2.3)}',
 '[2000-01-01,2000-01-05)', '{[2000-01-01,2000-01-05)}',
 '[2000-01-01 01:00,2000-01-02 02:00)', '{[2000-01-01 01:00,2000-01-02 02:00)}',
 '[2000-01-01 01:00+02,2000-01-02 02:00+02)',
 '{[2000-01-01 01:00+02,2000-01-02 02:00+02)}']


def cases():
    yield 'function hint', parse('select nonexistent_query_fn(1)'), sync
    yield 'array detail', parse("select '{1,2'::int[]"), sync
    yield 'window', parse('select x, sum(x) over (order by x) from generate_series(1,$1::int) x order by x'), describe, bind([b'3']), portal, execute(), sync
    yield 'lockstep SRFs', parse('select unnest(array[3,4]),generate_series(1,$1::int)'), describe, bind([b'3']), portal, execute(), sync
    yield 'table', simple('create table proto_data(a int primary key,b text)')
    yield 'describe explain', parse('explain (costs off) select * from proto_data where a=1'), \
        describe, bind(), portal, execute(), sync
    yield 'insert', parse('insert into proto_data values ($1,$2)', 'ins'), (b'D', b'Sins\0'), \
        bind([b'1', b"it's $1"], 'ins'), portal, execute(), sync
    yield 'infer', parse('select b, $2::int8, $3 from proto_data where a=$1'), describe, \
        bind([b'1', b'42', None]), portal, execute(), sync
    yield 'describe only', parse('select 1/0'), describe, sync
    yield 'catalog function arguments', parse("select set_config('search_path',$1,true), format_type($2,$3), quote_ident($4)"), \
        (b'D', b'S\0'), bind([b'public', b'23', b'-1', b'aB']), portal, execute(), sync
    yield 'ambiguous', parse('select $1 is null'), describe, sync
    yield 'pipeline rollback', bind([b'2', b'lose'], 'ins'), execute(), parse('select 1/(a-1) from proto_data'), bind(), \
        execute(), parse('select 4'), execute(), sync
    yield 'bind error', bind([], 'ins'), execute(), sync
    yield 'after error', parse('select 3'), bind(), execute(), sync
    yield 'empty', parse(''), describe, bind(), portal, execute(), sync
    yield 'multi', parse('select 1; select 2'), bind(), sync
    yield 'rolled back', simple('select count(*) from proto_data')
    yield 'prepare', simple('prepare plusone (int) as select $1 + 1; execute plusone(3+4)')
    yield 'sql to wire', bind([b'2'], 'plusone'), execute(), (b'C', b'Splusone\0'), sync
    yield 'wire to sql', simple("execute ins(2,'two'); deallocate prepare ins; deallocate all")
    yield 'suspend', parse('select a from proto_data order by a'), bind(portal='p'), \
        (b'D', b'Pp\0'), execute('p', 1), execute('p', 1), execute('p', 1), (b'C', b'Pp\0'), sync
    yield 'begin', simple('begin')
    yield 'hold', parse('select a from proto_data order by a'), bind(portal='p'), execute('p', 1), sync
    yield 'resume', execute('p'), sync
    yield 'failed', parse('select 1/(a-1) from proto_data'), bind(), execute(), sync
    yield 'aborted', simple('select 1')
    yield 'end', simple('rollback')
    types = (16, 21, 23, 20, 700, 701, 25, 1043, 1042, 19, 26)
    vals = [b'\1', pack('!h', -3), pack('!i', -7), pack('!q', 2**40), pack('!f', 1.5),
            pack('!d', -3.25), b'hi', b'yo', b'a ', b'id', pack('!I', 4000000000)]
    sql = 'select ' + ','.join('$%d' % i for i in range(1,12)) + ', -0.00001200'
    yield 'binary', parse(sql, types=types), describe, bind(vals, formats=[1], results=[1]), portal, execute(), sync
    extended = (1700, 1082, 1083, 1114, 1184, 1186, 114, 3802, 4072, 1009)
    text_values = [b'-123.4500', b'2000-01-02', b'00:00:01', b'2000-01-01 00:00:02',
                   b'2000-01-01 00:00:03+00', b'1 mon 2 days 3 seconds', b'{"b":1}',
                   b'{"b":1}', b'$.b', b'{a,NULL,"c d"}']
    binary_values = [pack('!6H', 2, 0, 0x4000, 4, 123, 4500), pack('!i', 1),
                     pack('!q', 1000000), pack('!q', 2000000), pack('!q', 3000000),
                     pack('!qii', 3000000, 2, 1), b'{"b":1}', b'\1{"b":1}', b'\1$.b',
                     pack('!6i', 1, 1, 25, 3, 1, 1) + b'a' + pack('!ii', -1, 3) + b'c d']
    projection = 'select ' + ','.join('$%d' % i for i in range(1, len(extended)+1))
    for fmt, values in enumerate((text_values, binary_values)):
        yield 'new types %d' % fmt, parse(projection, types=extended), describe, \
            bind(values, formats=[fmt], results=[1]), portal, execute(), sync
    yield 'typmod', parse('select $1::numeric(8,3),$2::timestamp'), describe, \
        bind([b'1.2345', b'2000-01-01'], results=[1]), portal, execute(), sync
    yield 'types table', simple('create table proto_types(n numeric(6,2),z timestamptz,j jsonb)')
    yield 'types text', simple('copy proto_types from stdin'), (b'd', b'1.235\t2000-01-01 01:00+01\t{"a":1}\n'), done
    yield 'types csv', simple('copy proto_types from stdin csv'), (b'd', b'2.5,2001-01-01,"{""b"":2}"\n'), done
    yield 'types csv out', simple('copy (select * from proto_types order by n) to stdout csv')
    yield 'types text out', simple('copy (select * from proto_types order by n) to stdout')
    # Nonempty typed endpoints and array headers exercise nested framing.
    payloads = [(21, pack('!h', -17)), (700, pack('!f', 1.25)), (17, b'\0\xff'),
                (2950, bytes(range(16))), (869, bytes([2,24,0,4,10,1,2,3])),
                (650, bytes([2,8,1,4,10,0,0,0])), (829, bytes(range(6))),
                (774, bytes(range(8)))]
    for single, multi, lo, hi in [
            (3904,4451,pack('!i',1),pack('!i',4)),
            (3926,4536,pack('!q',1),pack('!q',4)),
            (3906,4532,pack('!5H',1,0,0,0,1),pack('!5H',1,0,0,0,4)),
            (3912,4535,pack('!i',1),pack('!i',4)),
            (3908,4533,pack('!q',1),pack('!q',4)),
            (3910,4534,pack('!q',1),pack('!q',4))]:
        part = b'\2' + pack('!i', len(lo)) + lo + pack('!i', len(hi)) + hi
        payloads.extend([(single,part), (multi,pack('!ii',1,len(part)) + part)])
    arrays = [1005,1021,1001,2951,1041,651,1040,775,3905,6150,3927,6157,
              3907,6151,3913,6155,3909,6152,3911,6153]
    vectors = [(arr, pack('!8i',2,1,oid,1,0,2,-1,len(v)) + v + pack('!i',-1))
               for arr,(oid,v) in zip(arrays,payloads)]
    for label, group in [('scalar',payloads), ('array',vectors)]:
        projection = 'select ' + ','.join('$%d' % i for i in range(1,len(group)+1))
        yield 'binary ' + label, parse(projection, types=[o for o,v in group]), describe, \
            bind([v for o,v in group], formats=[1], results=[1]), portal, execute(), sync
    yield 'array inferred', parse('select $1::int2[], $2::numeric(8,2)[], 2 = any($3)'), describe, \
        bind([b'{1,NULL}',b'{1.235}',b'{2,3}'], results=[1]), portal, execute(), sync
    yield 'array null', parse('select $1::int4[], $2::inet'), describe, \
        bind([None,None], formats=[1], results=[1]), portal, execute(), sync
    yield 'wire copy table', simple('create table wire_copy(' + ','.join(
        'v%d %s' % (i,t) for i,t in enumerate(WIRE_TYPES)) + ')')
    yield 'wire copy input', simple('copy wire_copy from stdin'), \
        (b'd', ('\t'.join(WIRE_VALUES).replace('\\','\\\\') + '\n').encode()), done
    yield 'wire copy output', simple('copy wire_copy to stdout')
    yield 'wire copy drop', simple('drop table wire_copy')
    yield 'status set', simple("set timezone='UTC+03'; set intervalstyle='iso_8601'")
    yield 'styled binary', parse('select $1::timetz, $2::interval, $3::timestamptz'), describe, \
        bind([pack('!qi', 12000000, -7200), binary_values[5], binary_values[4]], formats=[1], results=[1]), portal, execute(), sync
    yield 'status reset', simple("reset timezone; reset intervalstyle")
    yield 'types cleanup', simple('drop table proto_types')
    yield 'typed index', simple('create table proto_ix(n numeric(8,2) primary key,d date,t time,'
                                   'ts timestamp,z timestamptz,i interval,j json,b jsonb,p jsonpath,a text[],tz timetz)')
    yield 'typed pipeline', parse('insert into proto_ix values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)', 'alltypes'), \
        bind(binary_values + [pack('!qi', 12000000, -7200)], stmt='alltypes', formats=[1]), execute(), \
        parse('copy proto_ix from stdin'), bind(), execute(), \
        (b'd', b'1.245\t2001-01-01\t12:00\t2002-01-01\t2003-01-01+00\t24 hours\t{}\t[1]\t$.a\t{x,NULL}\t12:00+02\n'), done, sync
    yield 'typed portal', parse('select * from proto_ix where n >= $1 order by n limit 2'), describe, \
        bind([b'-123.45'], portal='typed', results=[1]), execute('typed', 1), execute('typed'), sync
    yield 'typed output', simple('copy (select * from proto_ix order by n) to stdout')
    yield 'typed drop', simple('drop table proto_ix')
    yield 'read only status', simple('set default_transaction_read_only=on')
    yield 'read only reset', simple('reset default_transaction_read_only')
    yield 'mixed', parse('select $1::int, $2::text'), bind([pack('!i', 5), b'x'], formats=[1,0], results=[1,0]), portal, execute(), sync
    yield 'copy text', simple('copy proto_data from stdin'), (b'd', b'3\t\\1'), (b'd', b'01\\x42\\t\\\\\n4\t\\N\n'), done
    yield 'text out', simple('copy proto_data (b,a) to stdout')
    yield 'csv', simple("copy proto_data from stdin with (format csv, header, delimiter ';', null 'NA')"), \
        (b'd', b'a;b\n5;"multi\nline"'), (b'd', b'"!"\n6;NA\n'), done
    yield 'csv out', simple("copy (select a,b from proto_data order by a) to stdout with (format csv, header, force_quote (b))")
    yield 'bad row', simple('copy proto_data from stdin'), (b'd', b'7\tgood\nx\tbad\n'), done
    yield 'short row', simple('copy proto_data from stdin'), (b'd', b'7\n'), done
    yield 'bad csv', simple('copy proto_data from stdin csv'), (b'd', b'7,"oops'), done
    yield 'fail', simple('copy proto_data from stdin'), (b'f', z('stop'))
    yield 'extended copy', parse('copy proto_data from stdin'), bind(), execute(), (b'd', b'7\tlast\n'), done, sync
    yield 'custom csv', simple("copy proto_data from stdin with (format csv, quote '|', escape '!', delimiter ';')"), (b'd', b'8;|x!|!!y|\r\n'), done
    yield 'force all', simple("copy (select b from proto_data where a=8) to stdout with (format csv, quote '|', escape '!', force_quote *)")
    yield 'before index', parse('select a from proto_data where b=$1', 'seek'), \
        bind([b'two'], 'seek'), portal, execute(), sync
    yield 'index transaction', simple('begin')
    yield 'create index', parse('create unique index proto_b on proto_data(b)', 'build'), \
        (b'D', b'Sbuild\0'), bind(stmt='build'), portal, execute(), sync
    yield 'own index', bind([b'two'], 'seek'), execute(), sync
    yield 'undo create', simple('rollback')
    yield 'recreate', bind(stmt='build'), execute(), sync
    yield 'unique insert', parse('insert into proto_data values ($1,$2)'), \
        bind([b'9', b'two']), execute(), sync
    yield 'unique update', parse('update proto_data set b=$1 where a=$2'), \
        bind([b'two', b'1']), execute(), sync
    yield 'unique copy', parse('copy proto_data from stdin'), bind(), execute(), \
        (b'd', b'9\tfirst\n'), (b'd', b'10\ttwo\n'), done, sync
    yield 'unchanged heap', simple('select count(*) from proto_data')
    yield 'no stale index', bind([b'first'], 'seek'), execute(), sync
    yield 'reuse keys', parse('insert into proto_data select $1,$2'), \
        bind([b'9', b'first']), execute(), sync
    yield 'after create', bind([b'two'], 'seek'), execute(), sync
    yield 'index portal', parse('select a from proto_data where a>=8 order by a limit 2'), \
        bind(portal='ix'), execute('ix', 1), execute('ix'), sync
    yield 'drop index', parse('drop index proto_b'), describe, bind(), portal, execute(), sync
    yield 'after drop', bind([b'two'], 'seek'), execute(), sync
    yield 'remove probe', simple('delete from proto_data where a=9')
    yield 'insert returning', parse("insert into proto_data values($1,$2) returning a,b"), \
        describe, bind([b'99',b'trial'], results=[1]), portal, execute(), sync
    yield 'update conflict returning', parse("insert into proto_data values($1,$2) on conflict(a) "
        "do update set b=excluded.b where proto_data.a=$3 returning a,upper(b)"), \
        describe, bind([b'99',b'changed',b'99']), portal, execute(), sync
    yield 'nothing returning', parse("insert into proto_data values($1,$2) on conflict do nothing returning *"), \
        describe, bind([b'99',b'absent']), portal, execute(), sync
    yield 'update returning', parse("update proto_data set b=$1 where a=$2 returning a,b"), \
        describe, bind([b'again',b'99']), portal, execute(), sync
    yield 'delete returning', parse("delete from proto_data where a=$1 returning *"), \
        describe, bind([b'99']), portal, execute(), sync
    # Extended diagnostics retain DETAIL, including the failing row/key.
    yield 'constraint setup', simple("create table proto_child(id int not null, p int references proto_data, check(id>0))")
    yield 'check detail', parse("insert into proto_child values(-1,1) returning id"), bind(), execute(), sync
    yield 'not null detail', parse("insert into proto_child values(null,1)"), bind(), execute(), sync
    yield 'missing parent detail', parse("insert into proto_child values(1,99)"), bind(), execute(), sync
    yield 'savepoint', simple("begin; savepoint s; insert into proto_child values(1,1)")
    yield 'referenced parent detail', parse("delete from proto_data where a=1 returning a"), bind(), execute(), sync
    yield 'rollback to', parse("rollback to s"), bind(), execute(), sync
    yield 'constraint cleanup', simple("commit; drop table proto_child")
    yield 'generated setup', simple("create temp table proto_stored(a int, b int generated always as (a*2) stored, c text)")
    yield 'generated copy', parse('copy proto_stored from stdin'), bind(), execute(), (b'd', b'4\tfour\n5\tfive\n'), done, sync
    yield 'generated projection', simple('select * from proto_stored order by a')
    yield 'generated copy out', simple('copy proto_stored to stdout')
    yield 'generated explicit input', simple('copy proto_stored(b) from stdin')
    yield 'generated explicit output', simple('copy proto_stored(b) to stdout')
    yield 'disconnect during copy', None
    yield 'routine setup', simple("create function proto_inc(x int) returns int language sql return x+1; "
                                  "create function proto_change() returns trigger language plpgsql as $$ "
                                  "begin if new.a<0 then return null; end if; new.a:=proto_inc(new.a); return new; end $$; "
                                  "create trigger change before insert on proto_data for each row execute function proto_change()")
    yield 'routine parameters', parse('select proto_inc($1)'), describe, bind([b'41']), portal, execute(), sync
    yield 'trigger copy', parse('copy proto_data from stdin'), bind(), execute(), (b'd', b'10\tone\n-1\tskip\n11\ttwo\n'), done, sync
    yield 'check trigger', simple("select a,b from proto_data where a<0 or a>8 order by a; "
                                  "drop trigger change on proto_data; drop function proto_change(); drop function proto_inc(int)")
    # Do not request Describe here. User OIDs depend on the cluster's
    # allocation history, while all field OIDs in the payload are stable.
    yield 'named types', simple("create type proto_enum as enum ('z','a'); "
                                "create type proto_record as (i integer,t text); "
                                "create domain proto_positive as int check(value>0); "
                                "create table proto_check(v proto_positive)")
    yield 'enum binary', parse('select $1::proto_enum'), bind([b'z'], formats=[1], results=[1]), execute(), sync
    yield 'enum text', parse('select $1::proto_enum'), bind([b'a']), execute(), sync
    record = pack('!iIiiIi', 2, 23, 4, 42, 25, 3) + b'a,b'
    yield 'composite binary', parse('select $1::proto_record'), bind([record], formats=[1], results=[1]), execute(), sync
    yield 'composite null', parse("select row(9,null)::proto_record"), bind(results=[1]), execute(), sync
    yield 'domain copy', parse('copy proto_check from stdin'), bind(), execute(), (b'd', b'1\n-1\n'), done, sync
    yield 'domain copy rollback', simple('select count(*) from proto_check')
    yield 'drop named types', simple('drop table proto_check; drop domain proto_positive; drop type proto_enum,proto_record')
    yield 'prepare reader', simple('create role copy_reader; grant select(a),insert(a) on proto_data to copy_reader; set role copy_reader')
    yield 'column copy', simple('copy proto_data(a) to stdout')
    yield 'deny copy out', simple('copy proto_data to stdout')
    yield 'deny copy in', simple('copy proto_data from stdin')
    yield 'reader extended', parse('select a from proto_data order by a','reader'), bind([], 'reader'), execute(), sync
    yield 'reader revoke', simple('reset role; revoke select(a) on proto_data from copy_reader; set role copy_reader')
    yield 'reader cleanup', simple('reset role; revoke insert(a) on proto_data from copy_reader; drop role copy_reader')
    # errorMissingRTE: DETAIL names the entry out of reach; HINT suggests
    # its alias when visible, else LATERAL when that would reach it.
    yield 'scope setup', simple('create table proto_ja(x int); create table proto_jb(y int)')
    yield 'entry in outer join', simple('select * from proto_ja, proto_jb left join (select 1 as z) s on proto_ja.x = s.z')
    yield 'entry by alias', simple('select proto_ja.x from proto_ja as a')
    yield 'entry by alias outer', simple('select (select proto_ja.x from proto_jb) from proto_ja as a')
    yield 'entry needs lateral', simple('select * from proto_ja, (select proto_ja.x) s')
    yield 'aliased entry needs lateral', simple('select * from proto_ja a, (select proto_ja.x) s')
    yield 'aliased entry in outer join', simple('select * from proto_ja a, proto_jb left join (select 1 as z) s on proto_ja.x = s.z')
    yield 'joined entry needs lateral', simple('select * from proto_ja join proto_jb on true, (select proto_jb.y) s')
    yield 'scope cleanup', simple('drop table proto_ja, proto_jb')
    # DISCARD ALL takes prepared statements and portals with it, is refused
    # after another Execute in one pipeline, and commits at once.
    yield 'discard drops statements', parse('select 1', 'ds'), bind(stmt='ds', portal='dp'), parse('discard all'), describe, \
        bind(), portal, execute(), execute('dp'), sync
    yield 'discarded statement', bind(stmt='ds'), sync
    yield 'discard itself', parse('discard all', 'da'), bind(stmt='da'), execute(), bind(stmt='da'), sync
    yield 'discard in pipeline', parse('select 1'), bind(), execute(), parse('discard all'), bind(), execute(), sync
    yield 'discard then select', parse('discard all'), bind(), execute(), parse('select 1'), bind(), execute(), sync
    yield 'discard temp in pipeline', parse('select 1'), bind(), execute(), parse('discard temp'), describe, bind(), execute(), sync
    # The startup TimeZone is the session's reset value (PGC_S_CLIENT).
    yield 'startup timezone reset', 'startup timezone'
    # Settings in the startup packet, directly or in options (PGOPTIONS).
    yield 'startup settings', 'startup settings'
    # MERGE infers $n from the columns they are assigned to. RETURNING uses
    # expressions, as table OIDs in a row description depend on the cluster.
    yield 'merge setup', simple('create table proto_merge(k int primary key, v bigint, w text); '
                                "insert into proto_merge values(1,10,'a')")
    merge = ('merge into proto_merge t using (select $1::int as k) s on t.k=s.k '
             'when matched and t.v<$2 then update set v=$3, w=$4 '
             'when not matched then insert values(s.k,$3,$4) '
             'returning merge_action() as action, t.k+0 as k, t.v+0 as v, upper(t.w) as w')
    yield 'merge parameters', parse(merge, 'mp'), (b'D', b'Smp\0'), bind([b'1', b'100', b'11', b'b'], 'mp'), portal, execute(), sync
    yield 'merge inserts in binary', bind([b'2', b'100', b'22', b'c'], 'mp', results=[1]), execute(), sync
    yield 'merge in pipeline', bind([b'3', b'0', b'3', b'd'], 'mp'), execute(), bind([b'3', b'5', b'33', b'e'], 'mp'), execute(), sync
    yield 'merge second time', parse('merge into proto_merge t using (values($1::int),($1)) s(k) on t.k=s.k '
                                     'when matched then delete'), bind([b'1']), execute(), sync
    yield 'merge without returning', parse('merge into proto_merge t using (select $1::int as k) s on t.k=s.k '
                                           'when matched then delete'), (b'D', b'S\0'), bind([b'3']), portal, execute(), sync
    yield 'merge cleanup', simple('select * from proto_merge order by k; drop table proto_merge')
    yield 'atomic', simple('select count(*) from proto_data; drop table proto_data')

    yield from cursors()
    yield from latin1()
    yield from charsets()
    yield from orm()
    yield from parameter_errors()
    yield from xml()
    yield from binary_copy()
    yield from copy_options()
    yield from copy_together()
    yield from copy_end()
    yield from copy_skip()
    yield from copy_large()


def latin1():
    """A LATIN1 session: every byte below is sent and compared as it is."""
    def query(sql):
        return b'Q', sql + b'\0'

    def statement(sql, types=()):
        return b'P', b'\0' + sql + b'\0' + vector('I', types)

    yield 'latin1 session', query(b"set client_encoding = 'latin1'")
    yield 'latin1 table', query(b'create table proto_latin(t text); insert into proto_latin values (\'\xe9t\xe9\')')
    yield 'latin1 rows', query(b'select t as "\xe9", length(t), octet_length(t), convert_to(t, \'utf8\') from proto_latin')
    yield 'latin1 notice and error', query(b'drop table if exists "\xe9"; ' +
        b"do $$begin raise exception '\xfc' using detail = '\xf6', hint = '\xe4'; end$$")
    yield 'latin1 untranslatable row', query(
        b"insert into proto_latin values (chr(8364)); select t from proto_latin")
    yield 'latin1 untranslatable rows after a row', query(b"select chr(n) from (values (233), (8364)) v(n)")
    yield 'latin1 untranslatable name', query(b'select 1 as U&"\\20AC"')
    yield 'latin1 untranslatable notice', query(b"do $$begin raise notice '%', chr(8364); end$$")
    yield 'latin1 untranslatable error', query(b"do $$begin raise exception '%', chr(8364); end$$")
    yield 'latin1 zero byte', statement(b'select $1::text', [25]), bind([b'a\0']), execute(), sync
    yield 'latin1 text parameter', statement(b'select $1::text, length($1), \'\xe9\'', [25]), \
        bind([b'\xe9\xff']), portal, execute(), sync
    array = pack('!iiiiii', 1, 0, 25, 1, 1, 1) + b'\xe9'
    yield 'latin1 binary parameters', statement(b'select $1::text, $2::text[], $3::jsonb, $4::bytea', [25, 1009, 3802, 17]), \
        bind([b'\xe9', array, b'\x01"\xe9"', b'\xe9'], formats=[1], results=[1]), execute(), sync
    yield 'latin1 untranslatable binary', statement(b'select chr(8364)'), bind(results=[1]), execute(), sync
    yield 'latin1 described', statement(b'select t as "\xe9" from proto_latin'), describe, sync
    yield 'latin1 notification', query(b"listen proto_ch; select pg_notify('proto_ch', '\xe9'); ")
    yield 'latin1 copy out', query(b'copy proto_latin to stdout with (header)')
    yield 'latin1 copy delete', query(b"delete from proto_latin where t = U&'\\20AC'")
    yield 'latin1 copy in', query(b'copy proto_latin from stdin'), (b'd', b'\xfc\xfe\n'), done
    yield 'latin1 copy back', query(b'copy proto_latin to stdout')
    yield 'latin1 cleanup', query(b"drop table proto_latin; unlisten *; reset client_encoding")


def charsets():
    """Other encodings with one byte for a character: WIN1252 is what psql on Windows asks for."""
    def query(sql):
        return b'Q', sql + b'\0'

    def statement(sql, types=()):
        return b'P', b'\0' + sql + b'\0' + vector('I', types)

    yield 'win1252 session', query(b"set client_encoding = 'win1252'; show client_encoding")
    yield 'win1252 table', query(b"create table proto_win(t text); insert into proto_win values ('\x80 \x93\xe9\x94')")
    yield 'win1252 rows', query(b'select t as "\x80", length(t), octet_length(t), convert_to(t, \'utf8\') from proto_win')
    yield 'win1252 no such character', query(b"select '\x81'")
    yield 'win1252 no such character in a name', statement(b'select 1 as "\x9d"'), describe, sync
    yield 'win1252 after it', query(b"select '\xfe'")
    yield 'win1252 notice and error', query(b'drop table if exists "\x9c"; ' +
        b"do $$begin raise exception '\x99' using detail = '\x85', hint = '\x8a'; end$$")
    yield 'win1252 untranslatable', query(b"select chr(n) from (values (8364), (1078)) v(n)")
    yield 'win1252 text parameter', statement(b'select $1::text, length($1)', [25]), bind([b'\x80\xff']), portal, execute(), sync
    yield 'win1252 bad text parameter', statement(b'select $1::text', [25]), bind([b'a\x8d']), execute(), sync
    yield 'win1252 zero byte', statement(b'select $1::text', [25]), bind([b'a\0']), execute(), sync
    array = pack('!iiiiii', 1, 0, 25, 1, 1, 1) + b'\x80'
    yield 'win1252 binary parameters', statement(b'select $1::text, $2::text[], $3::jsonb, $4::bytea', [25, 1009, 3802, 17]), \
        bind([b'\x80', array, b'\x01"\x80"', b'\x80'], formats=[1], results=[1]), execute(), sync
    yield 'win1252 bad binary parameter', statement(b'select $1::text', [25]), bind([b'\x90'], formats=[1]), execute(), sync
    yield 'win1252 notification', query(b"listen proto_ch; select pg_notify('proto_ch', '\x80'); ")
    yield 'win1252 copy out', query(b'copy proto_win to stdout with (header)')
    yield 'win1252 copy in', query(b'copy proto_win from stdin'), (b'd', b'\x8a\x8e\n'), done
    yield 'win1252 copy bad', query(b'copy proto_win from stdin'), (b'd', b'ok\n\x81\n'), done
    yield 'win1252 copy latin2', query(b"copy proto_win from stdin with (encoding 'latin2')"), (b'd', b'\xb1\n'), done
    yield 'win1252 copy to win1250', query(b"copy (select chr(261) || chr(8364)) to stdout with (encoding 'win1250')")
    yield 'win1252 copy to koi8r', query(b"copy (select chr(1078)) to stdout with (encoding 'koi8r')")
    yield 'win1252 copy to koi8r, lacking', query(b"copy (select chr(8364)) to stdout with (encoding 'koi8r')")
    yield 'win1252 cleanup', query(b"drop table proto_win; unlisten *; reset client_encoding")
    for name, sample in [('win1251', b'\xc6\xb9'), ('koi8r', b'\xd6\x80'), ('latin9', b'\xa4\xbd'), ('iso_8859_7', b'\xe1\xa4'),
                         ('win1255', b'\xe0\xa4'), ('win874', b'\xa1\x80'), ('win1258', b'\xd0\xfe'), ('win866', b'\xb0\x80')]:
        yield name + ' session', query(b"set client_encoding = '" + name.encode() + b"'")
        yield name + ' text', query(b"select '" + sample + b"', length('" + sample + b"'), convert_to('" + sample + b"', 'utf8')")
        yield name + ' lacking', query(b"select '\\xf09f9880'::bytea::text, chr(128512)")
        yield name + ' end', query(b'reset client_encoding')


def cursors():
    """SQL cursors: one namespace with portals, binary FETCH and HOLD."""
    def named(kind, name):
        return b'D' if kind != 'close' else b'C', (b'S' if kind == 'statement' else b'P') + z(name)
    yield 'cursor table', simple("create table proto_cur(a int primary key, b text); "
                                 "insert into proto_cur values (1,'a'),(2,'b'),(3,'c'),(4,null)")
    yield 'cursor begin', simple('begin')
    yield 'declare with a parameter', parse('declare d cursor for select a, b from proto_cur where a >= $1 order by a', types=(23,)), \
        describe, bind([b'2']), portal, execute(), sync
    yield 'execute a cursor', named('portal', 'd'), execute('d', 1), execute('d', 1), execute('d'), execute('d'), sync
    yield 'fetch binary', parse('fetch backward all from d'), describe, bind(results=[1]), portal, execute(), sync
    yield 'fetch in parts', parse('fetch all from d', 'f'), named('statement', 'f'), bind(stmt='f', portal='fp', results=[1]), \
        execute('fp', 1), execute('fp'), sync
    yield 'move', parse('move backward all in d'), describe, bind(), execute(), sync
    yield 'close portal', named('close', 'd'), execute('d'), sync
    yield 'closed', simple('rollback')
    yield 'portal over cursor', simple('begin; declare d cursor for select 1')
    yield 'duplicate portal', parse('select 2'), bind(portal='d'), sync
    yield 'rollback duplicate', simple('rollback')
    yield 'cursor over portal', simple('begin')
    yield 'open portal', parse('select a from proto_cur'), bind(portal='p'), sync
    yield 'duplicate cursor', simple('declare p cursor for select 1')
    yield 'rollback cursor', simple('rollback')
    yield 'binary cursor', simple("begin; declare bc binary cursor for select a, b, a::numeric / 4, a > 1 from proto_cur order by a")
    yield 'binary simple fetch', simple('fetch 2 in bc')
    yield 'binary describe', named('portal', 'bc'), execute('bc', 1), sync
    yield 'binary extended fetch', parse('fetch bc'), describe, bind(), portal, execute(), sync
    yield 'binary done', simple('move bc; close bc; rollback')
    yield 'hold', parse('declare h cursor with hold for select a from proto_cur order by a'), bind(), execute(), sync
    yield 'held execute', named('portal', 'h'), execute('h', 1), sync
    yield 'held fetch', simple('fetch h')
    yield 'held close', parse('close h'), describe, bind(), execute(), sync
    yield 'gone', named('portal', 'h'), sync
    yield 'unknown fetch', parse('fetch nope'), describe, bind(), execute(), sync
    yield 'unknown execute', execute('nope'), sync
    yield 'declare outside', parse('declare o cursor for select 1'), bind(), execute(), sync
    yield 'aborted', simple('begin; declare e cursor for select 1')
    yield 'abort it', simple('select 1/0')
    yield 'aborted execute', execute('e'), sync
    yield 'aborted end', simple('rollback')
    yield 'no scroll', simple('begin; declare n no scroll cursor for select a from proto_cur order by a; move 3 n')
    yield 'backward', parse('fetch prior n'), bind(), execute(), sync
    yield 'backward end', simple('rollback')
    yield 'close all', simple('begin; declare x cursor for select 1; declare y cursor with hold for select 2; fetch x; close all; commit')
    yield 'cursor cleanup', simple('drop table proto_cur')
    # NotificationResponse comes after the commit, before ReadyForQuery.
    yield 'listen', parse('listen proto_channel'), describe, bind(), execute(), sync
    yield 'notify simple', simple("notify proto_channel, 'simple'")
    yield 'notify extended', parse("notify proto_channel, 'extended'"), describe, bind(), execute(), sync
    yield 'notify pipeline', parse('select pg_notify($1,$2)'), bind([b'proto_channel', b'one']), execute(), \
        bind([b'proto_channel', b'two']), execute(), (b'H', b''), sync
    yield 'listening', parse('select pg_listening_channels()'), describe, bind(), execute(), sync
    yield 'notify block', simple("begin; notify proto_channel, 'block'")
    yield 'notify block end', simple('commit')
    yield 'advisory void', parse('select pg_advisory_lock($1), pg_try_advisory_lock($2,$3)'), describe, \
        bind([b'5', b'6', b'7']), portal, execute(), sync
    yield 'advisory unlock', parse('select pg_advisory_unlock($1), pg_advisory_unlock($2)'), \
        bind([b'5', b'5'], results=[1]), execute(), sync
    yield 'record function', simple("create function proto_rec(int) returns setof record language sql "
                                    "as 'select $1, ''x''::text'")
    yield 'record call columns', parse('select * from proto_rec($1) as t(a int, b text)', 'rec'), (b'D', b'Srec\0'), \
        bind([b'5'], 'rec'), portal, execute(), sync
    yield 'record function cleanup', simple('drop function proto_rec(int)')
    yield 'unlisten', simple('unlisten *; select pg_advisory_unlock_all()')
    yield from own_types()


def orm():
    """What object mappers read: error fields and parameter types."""
    yield 'error fields setup', simple('drop schema if exists proto_orm cascade; create schema proto_orm; '
        'create domain proto_orm.pos as int check (value > 0); '
        'create table proto_orm.p(id int primary key, a int not null, b proto_orm.pos, c int constraint cpos check (c > 0)); '
        'create table proto_orm.ch(pid int constraint chfk references proto_orm.p)')
    insert = 'insert into proto_orm.p values ($1,$2,$3,$4)'
    yield 'error fields prepare', parse(insert, 'ef'), bind([b'1', b'1', b'1', b'1'], 'ef'), execute(), sync
    for label, values in (('unique', [b'1', b'1', b'1', b'1']), ('not null', [b'2', None, b'1', b'1']),
                          ('check', [b'2', b'1', b'1', b'-1'])):
        yield 'error fields ' + label, bind(values, 'ef'), execute(), sync
    yield 'error fields domain', simple('insert into proto_orm.p values (9,9,-1,9)')
    yield 'error fields foreign key', simple('insert into proto_orm.ch values (7)')
    for label, sql in (
            ('oid columns', 'select 1 from pg_class c, pg_namespace n where c.oid=$1 and n.nspname=$2 '
                            'and c.relnamespace=$3 and c.reltype=$4'),
            ('oid lists', 'select 1 from pg_class c where c.oid = any($1) and c.relname = any($2) and c.reltype <> all($3)'),
            ('oid in', 'select 1 from pg_class c where c.oid in ($1,$2) and c.relname in ($3,\'a\')'),
            ('reg casts', 'select 1 from pg_attribute where attrelid = $1::regclass and atttypid = $2'),
            ('regtype', 'select $1::regtype, $2::regtype[], $3::oidvector')):
        yield 'parameters ' + label, parse(sql), (b'D', b'S\0'), sync
    yield 'prepared list setup', parse('select $1::int', 'listed'), \
        parse('insert into proto_orm.ch values ($1)', 'lw'), sync
    yield 'prepared list', simple('select name, statement, parameter_types, result_types, from_sql, generic_plans, '
                                  "custom_plans from pg_prepared_statements where name in ('listed','lw') order by 1")
    yield 'prepared list closed', (b'C', b'Slisted\0'), (b'C', b'Slw\0'), (b'C', b'Sef\0'), sync
    yield 'prepared list after close', simple("select count(*) from pg_prepared_statements where name in ('listed','lw')")
    yield 'cached plan setup', simple('create table proto_orm.plan(a int)')
    yield 'cached plan prepare', parse('select * from proto_orm.plan', 'star'), sync
    yield 'cached plan changed', simple('alter table proto_orm.plan add b int; begin')
    yield 'cached plan error', bind(stmt='star'), execute(), sync
    yield 'cached plan rollback', simple('rollback')
    yield 'cached plan closed', (b'C', b'Sstar\0'), sync
    yield 'error fields cleanup', simple('drop schema proto_orm cascade')


def parameter_errors():
    """Errors in a parameter's value name the portal and the parameter."""
    for portal_name in ('', 'p1'):
        for label, oid, fmt, value in [('text integer', 23, 0, b'x'), ('empty integer', 23, 0, b''), ('bad utf8', 25, 0, b'a\xff'), ('binary utf8', 25, 1, b'a\xff'),
                                       ('short integer', 23, 1, b'\0\1'), ('long integer', 23, 1, b'\0\0\0\0\1'), ('format', 23, 2, b'1'), ('jsonb version', 3802, 1, b'\2{}'),
                                       ('uuid', 2950, 1, b'1'), ('array', 1007, 0, b'{1'), ('boolean', 16, 1, b'')]:
            yield 'parameter %s %s' % (portal_name or 'unnamed', label), parse('select $1::text, $2', types=[25, oid]), \
                bind([b'1', value], portal=portal_name, formats=[0, fmt]), execute(portal_name), sync


def xml():
    """xml in both formats, with and without a declaration."""
    texts = [b'<a>x</a>', b'x<b/>', '<a>\u00e5</a>'.encode(), b'<?xml version="1.0"?><a/>', b'<?xml version="1.0" encoding="UTF-8"?><a/>',
             b'<?xml version="1.1" standalone="yes"?><a/>', b'']
    yield 'xml setup', simple('create table proto_xml(n int, d xml)')
    for fmt in (0, 1):
        for i, text in enumerate(texts):
            yield 'xml parameter %d %d' % (fmt, i), parse('select $1::xml, $1::xml::text', types=[142]), describe, \
                bind([text], formats=[fmt], results=[fmt]), portal, execute(), sync
    yield 'xml latin1 parameter', parse('select $1::xml::text', types=[142]), \
        bind([b'<?xml version="1.0" encoding="ISO-8859-1"?><a>\xe5</a>'], formats=[1]), execute(), sync
    rows = b''.join(pack('!hii', 2, 4, n) + pack('!i', len(t)) + t for n, t in enumerate(texts))
    yield 'xml copy in', simple('copy proto_xml from stdin binary'), \
        (b'd', b'PGCOPY\n\xff\r\n\0' + pack('!ii', 0, 0) + rows + pack('!h', -1)), (b'c', b'')
    yield 'xml copy out', simple('copy (select * from proto_xml order by n) to stdout binary')
    yield 'xml copy text', simple('copy (select * from proto_xml order by n) to stdout')
    yield 'xml array', parse('select array_agg(d order by n) from proto_xml'), bind(results=[1]), execute(), sync
    yield 'xml latin1', simple("set client_encoding = 'latin1'")
    for i, text in enumerate([b'<a>\xe5</a>', b'<a>\xc3\xa5</a>', b'<?xml version="1.0" encoding="LATIN1"?><a>\xe5</a>', b'<?xml version="1.0" standalone="no"?><a/>']):
        for fmt in (0, 1):
            yield 'xml latin1 session %d %d' % (fmt, i), parse('select $1::xml, length($1::xml::text), array[$1::xml]', types=[142]), \
                bind([text], formats=[fmt], results=[fmt]), execute(), sync
    yield 'xml latin1 end', simple('reset client_encoding')
    yield 'xml cleanup', simple('drop table proto_xml')


def binary_copy():
    """COPY in the binary format, as pgx and Npgsql load rows."""
    head = b'PGCOPY\n\xff\r\n\0' + pack('!ii', 0, 0)
    end = pack('!h', -1)

    def row(*fields):
        return pack('!h', len(fields)) + b''.join(pack('!i', -1) if f is None else pack('!i', len(f)) + f for f in fields)

    def number(n):
        return pack('!i', n)

    def load(*frames, into='proto_bin(a, b)'):
        return (simple('copy %s from stdin (format binary)' % into),) + tuple((b'd', f) for f in frames) + (done,)

    yield 'binary setup', simple("create type proto_mood as enum ('sad', 'glad'); create domain proto_even as int check (value % 2 = 0); "
                                 'create type proto_pair as (x int, y text); create table proto_bin(a int primary key, b varchar(5) not null)')
    one, two = row(number(1), b'one'), row(number(2), b'two')
    yield ('binary in',) + load(head + one + two + end)
    yield ('binary in bytes',) + load(*[bytes([c]) for c in head + row(number(3), b'') + end])
    yield ('binary in extension',) + load(b'PGCOPY\n\xff\r\n\0' + pack('!ii', 7, 5) + b'ab', b'cde' + row(number(4), b'\xc3\xa5')[:9], row(number(4), b'\xc3\xa5')[9:])
    yield 'binary out', simple('copy proto_bin to stdout binary')
    yield 'binary out columns', simple('copy binary proto_bin (b) to stdout')
    yield 'binary out query', simple('copy (select null::int, * from proto_bin where a = 1) to stdout with (format binary)')
    yield 'binary out empty', simple("copy (select 1 where false) to stdout with (format 'binary')")
    yield 'binary extended', parse('copy proto_bin from stdin with binary'), bind(), execute(), (b'd', head + row(number(5), b'x') + end), done, sync
    for name, frames in [
            ('nothing', []), ('text', [b'1\tone\n']), ('short text', [b'1\n']), ('no flags', [head[:13]]), ('no length', [head[:17]]),
            ('flags', [head[:11] + pack('!ii', 1 << 20, 0)]), ('oids', [head[:11] + pack('!ii', 1 << 16, 0)]),
            ('extension', [head[:15] + pack('!i', 9) + b'abc']), ('negative extension', [head[:15] + pack('!i', -2)]),
            ('few fields', [head + row(number(6)) + end]), ('many fields', [head + one.replace(b'one', b'six') + row(number(6), b'', b'')]),
            ('cut field', [head + row(number(6), b'six')[:-1]]), ('cut length', [head + row(number(6), b'six')[:12]]), ('cut row', [head + b'\0\2']),
            ('one byte', [head + b'\0']), ('field size', [head + pack('!hii', 2, -2, 0)]), ('after the end', [head + end + b'x']),
            ('frame after the end', [head + end, b'x']), ('long integer', [head + row(b'12345', b'x')]), ('no text', [head + row(number(6), b'\xff')]),
            ('duplicate', [head + row(number(7), b'x') + one]), ('null', [head + row(number(7), None)]), ('too long', [head + row(number(7), b'123456')])]:
        yield ('binary ' + name,) + load(*frames)
    yield 'binary fail', simple('copy proto_bin from stdin binary'), (b'd', head + one), (b'f', z('stop'))
    yield 'binary left', simple('select * from proto_bin order by a')
    for options in ("format binary, delimiter ','", "format binary, null 'x'", 'format binary, header', 'format binary, quote \'"\'',
                    'format binary, escape \'"\'', 'format binary, force_quote *', "format 'BINARY'", 'format xyz', 'format binary, format csv'):
        yield 'binary option ' + options, simple('copy proto_bin to stdout (%s)' % options)
    yield 'binary option csv', simple('copy proto_bin to stdout binary csv')
    yield 'binary option twice', simple('copy binary proto_bin to stdout binary')
    yield 'binary option query', simple('copy binary (select 1) to stdout')
    yield 'binary types', simple('create table proto_kinds(n int, m proto_mood, e proto_even, p proto_pair, o oid, c regclass, s name, os oid[], ns name[], '
                                 'r int4range, j jsonb, t timestamptz, q numeric(6,2), f char(3), l bool, i interval)')
    pair = pack('!iiiiii', 2, 23, 4, 9, 25, 2) + b'hi'
    kinds = [number(1), b'glad', number(4), pair, pack('!I', 4000000000), number(1259), b'a name', pack('!iiiiiiI', 1, 0, 26, 1, 1, 4, 3000000000),
             pack('!iiiiii', 1, 0, 19, 1, 1, 2) + b'ab', b'\x02' + number(4) + number(1) + number(4) + number(5), b'\x01{"a": [1]}',
             pack('!q', 86400000001), pack('!hhhhhh', 2, 0, 0, 2, 12, 5000), b'ab', b'\1', pack('!qii', 1500000, 2, 3)]
    yield ('binary types in',) + load(head + row(*kinds) + row(*[None] * len(kinds)) + end, into='proto_kinds')
    yield 'binary types text', simple('select n, m::text, e, p::text, o, c, s, os, ns, r, j, t, q, f, l, i from proto_kinds order by n')
    yield 'binary types out', simple('copy proto_kinds to stdout binary')
    yield ('binary enum label',) + load(head + row(number(2), b'mad'), into='proto_kinds(n, m)')
    yield ('binary domain check',) + load(head + row(number(2), number(3)), into='proto_kinds(n, e)')
    yield ('binary numeric',) + load(head + row(number(2), pack('!hhhhh', 1, 1, 0, 0, 5)), into='proto_kinds(n, q)')
    yield 'binary latin1', simple("set client_encoding = 'latin1'")
    yield ('binary latin1 in',) + load(head + row(number(8), b'\xe5\xe4') + end)
    yield 'binary latin1 out', simple('copy (select a, b, array[b] from proto_bin where a in (4, 8) order by a) to stdout binary')
    yield 'binary latin1 untranslatable', simple('copy (select chr(8364)) to stdout binary')
    yield 'binary cleanup', simple('reset client_encoding; drop table proto_bin, proto_kinds; drop type proto_pair, proto_mood; drop domain proto_even')


def copy_end():
    """What ends the data of COPY FROM besides CopyDone: a line of `\\.`, and in
    text format also one behind the last value of a row."""
    yield 'end table', simple('create table proto_end(a text, b text); create table proto_line(a text)')
    for name, data, tail in (
            ('csv', b'1,2\n\\.\n3,4\n', 'csv'), ('csv alone', b'\\.\n', 'csv'), ('csv crlf', b'1,2\r\n\\.\r\n3,4\r\n', 'csv'),
            ('csv header', b'a,b\n1,2\n\\.\n3,4\n', '(format csv, header)'), ('csv open header', b'a,"b\n1,2\n', '(format csv, header)'), ('csv open names', b'a,"b\n1,2\n', '(format csv, header match)'), ('csv quoted', b'"\\.",2\n\\.,3\n\\.x,4\n', 'csv'),
            ('text', b'1\t2\n\\.\n3\t4\n', ''), ('text behind a value', b'1\tab\\.\n3\t4\n', ''), ('text empty value', b'1\t\\.\n3\t4\n', ''),
            ('text inside', b'1\tab\\.c\n3\t4\n', ''), ('text escaped', b'1\t\\\\.\n3\t4\n', '')):
        yield 'end ' + name, simple('truncate proto_end; copy proto_end from stdin ' + tail), (b'd', data), done
        yield 'end %s rows' % name, simple('select * from proto_end order by a')
    yield 'end one column', simple('copy proto_line from stdin csv'), (b'd', b'x\n\\.\ny\n'), done
    yield 'end one column rows', simple('select * from proto_line order by a; drop table proto_end, proto_line')


def copy_skip():
    """The rows that ON_ERROR ignore leaves out for a value of a type that
    CREATE TYPE made, and the marker of DEFAULT, which is looked at first."""
    yield 'skip types', simple("create type skip_pair as (a int, b text); create type skip_mood as enum ('ok'); "
                               'create domain skip_pos as int check (value > 0); create type skip_both as (p skip_pair, n skip_pos)')
    ignore = '(on_error ignore, log_verbosity verbose)'
    for kind, values in (('skip_pair', (b'(1)', b'(1,2,3)', b'x', b'(x,1)', b'(1,2)')), ('skip_pair[]', (b'{x}', b'{"(1)"}', b'{', b'{"(1,2)"}')),
                         ('skip_both', (b'(,-1)', b'("(1)",1)', b'("(1,2)",x)', b'("(1,2)",3)')), ('skip_mood', (b'bad', b'ok')), ('skip_mood[]', (b'{ok,bad}', b'{ok}'))):
        lines = b''.join(b'%d\t%s\n' % (n, v) for n, v in enumerate(values))
        yield 'skip %s table' % kind, simple('create table proto_skip(a int, v %s, c int default 7, d int)' % kind)
        yield 'skip ' + kind, simple('copy proto_skip(a, v) from stdin ' + ignore), (b'd', lines), done
        yield 'skip %s stop' % kind, simple('copy proto_skip(a, v) from stdin'), (b'd', lines), done
        yield 'skip %s rows' % kind, simple('select a, v::text, c, d from proto_skip order by a; drop table proto_skip')
    yield 'skip marker table', simple('create table proto_skip(a int, c int default 7, d int)')
    yield 'skip marker', simple("copy proto_skip from stdin (on_error ignore, default 'D')"), (b'd', b'x\tD\tD\n'), done
    yield 'skip marker rows', simple('select * from proto_skip; drop table proto_skip; drop type skip_both, skip_pair, skip_mood; drop domain skip_pos')


def copy_large():
    """More than 4 MB at once, which threads make into pages of the table and
    leaves of its indexes. The keys come in every order, behind those there
    are and between them, and some of them twice."""
    def load(name, rows, tail='', into='proto_large'):
        data = b''.join(b'%s\t%d\t%s\n' % (b'\\N' if a is None else b'%d' % a if isinstance(a, int) else a, b, b't%07d' % (b * 7919 % 1000003) + b'x' * 70)
                        for a, b in rows)
        frames = tuple((b'd', data[at:at + 60000]) for at in range(0, len(data), 60000))
        return ('large ' + name, simple('copy %s from stdin %s' % (into, tail)), *frames, done)

    def look(name, table='proto_large'):
        # By way of the table, and of each index.
        return 'large %s rows' % name, simple(
            f'select count(*), sum(a::bigint), sum(b::bigint), min(t), max(t), count(distinct t) from {table}; '
            f'set enable_seqscan = off; set enable_bitmapscan = off; select count(*), sum(b) from {table} where a between 1000 and 90000; '
            f'select a, b from {table} where a > 59990 order by a limit 3; select a, b from {table} order by a desc nulls last limit 2; '
            f'select b, t from {table} order by t desc, b limit 3; select b, t from {table} where t like \'t05%\' order by t desc, b limit 3; '
            f'select a, b from {table} where b % 1000 = 7 order by b % 1000, a limit 3; reset enable_seqscan; reset enable_bitmapscan')

    count = 52000
    mixed = [(n * 7919) % count for n in range(count)]
    yield 'large setup', simple('create table proto_large(a int primary key, b int not null, t text); create index on proto_large(t desc, b); '
                                'create index on proto_large(b)')
    yield load('rising', ((n * 2, n) for n in range(count)))
    yield look('rising')
    yield load('between', ((n * 2 + 1, n) for n in mixed))
    yield look('between')
    yield load('falling', ((300000 - n, n) for n in range(count)))
    yield look('falling')
    # The first bad line is the one that is told.
    yield load('twice', ((400000 + (n if n != 51000 else 17), n) for n in range(count)))
    yield load('there already', ((400000 + n if n != 30000 else 5, n) for n in range(count)))
    yield load('twice before a bad value', ((b'x' if n == 40001 else 400000 + (n if n != 40000 else 17), n) for n in range(count)))
    yield load('bad value before twice', ((b'x' if n == 40000 else 400000 + (n if n != 40001 else 17), n) for n in range(count)))
    yield load('null', ((None if n == 45000 else 400000 + n, n) for n in range(count)))
    yield load('ignored', ((b'x' if n % 25000 == 3 else 400000 + n, n) for n in range(count)), '(on_error ignore)')
    yield look('ignored')
    yield 'large begin', simple('begin; delete from proto_large where a >= 200000; savepoint s')
    yield load('undone', ((500000 + n, n) for n in range(count)))
    yield 'large back', simple('rollback to s')
    yield load('again', ((500000 + n, n) for n in mixed))
    yield 'large commit', simple('update proto_large set a = a + 1000000 where a between 500000 and 500010; commit')
    yield look('again')
    yield 'large nulls setup', simple('create table proto_large_null(a int unique, b int unique nulls not distinct, t text)')
    yield load('nulls', ((None if n % 3 == 0 else n, n) for n in mixed), into='proto_large_null')
    yield look('nulls', 'proto_large_null')
    yield load('nulls and twice', ((None, count + n % 51999) for n in range(count)), into='proto_large_null')
    yield load('nulls again', ((None, count + n) for n in mixed), into='proto_large_null')
    yield look('nulls again', 'proto_large_null')
    # Keys in no order, of which one comes again much later.
    yield 'large mixed setup', simple('truncate proto_large; truncate proto_large_null')
    yield load('mixed twice', ((n if at != 51000 else mixed[17], n) for at, n in enumerate(mixed)))
    yield load('mixed', ((n * 3, n) for n in mixed))
    yield look('mixed')
    yield load('mixed there already', ((n * 3 + (1 if at != 50000 else 0), n) for at, n in enumerate(mixed)))
    yield load('mixed twice between', ((n * 3 + 1 if at != 51000 else mixed[17] * 3 + 1, n) for at, n in enumerate(mixed)))
    yield load('mixed and a bad value', ((b'x' if at == 51500 else n * 3 + 1, n) for at, n in enumerate(mixed)))
    yield load('mixed between', ((n * 3 + 1, n) for n in mixed))
    yield look('mixed between')
    yield load('mixed nulls', ((None if n % 3 else n, n if at != 51900 else mixed[3]) for at, n in enumerate(mixed)), into='proto_large_null')
    yield load('mixed after rising', ((n if n < 20000 else 20000 + mixed[n], n) for n in range(count)), into='proto_large_null')
    yield 'large cleanup', simple('drop table proto_large, proto_large_null')


def copy_together():
    """COPY writes up to 1000 rows or 64 kB of text together, so an error in
    a later row comes before a duplicate key in an earlier one."""
    def load(name, data, into='proto_many', tail=''):
        return 'together ' + name, simple('copy %s from stdin %s' % (into, tail)), (b'd', data), done

    def rows(first, last, width=0):
        return b''.join(b'%d\tk%d%s\t1\n' % (n, n, b'x' * width) for n in range(first, last + 1))

    yield 'together setup', simple(
        'create table proto_many(a int primary key, b text unique, c int check (c < 100)); '
        'create unique index proto_many_part on proto_many(c) where c > 50; create unique index proto_many_low on proto_many(lower(b)); '
        "insert into proto_many values (1, 'one', 1)")
    yield load('same key', b'2\ta\t1\n3\tb\t1\n2\tc\t1\n')
    yield load('stored key', b'2\ta\t1\n1\tb\t1\n3\tc\t1\n')
    yield load('second index', b'2\ta\t1\n3\ta\t1\n2\tc\t1\n')
    yield load('two in a row', b'2\ta\t1\n1\tone\t1\n')
    yield load('expression', b'2\ta\t1\n3\tb\t1\n4\tA\t1\n')
    yield load('partial', b'2\ta\t60\n3\tb\t1\n4\tc\t1\n5\td\t60\n')
    yield load('nulls', b'2\t\\N\t\\N\n3\t\\N\t51\n4\t\\N\t\\N\n')
    yield load('later value', b'1\ta\t1\n3\tb\tx\n')
    yield load('later check', b'1\ta\t1\n3\tb\t100\n')
    yield load('later null', b'1\ta\t1\n\\N\tb\t1\n')
    yield load('later row full', rows(10, 11) + rows(10, 1010) + b'x\n')
    yield load('last of the full', rows(10, 1008) + b'10\ta\t1\nx\n')
    yield load('first after the full', rows(10, 1009) + b'10\ta\t1\nx\n')
    yield load('long rows', rows(10, 11) + rows(10, 90, 1000) + b'x\n')
    yield load('fewer long rows', rows(10, 11) + rows(10, 60, 1000) + b'x\n')
    yield load('across', rows(10, 1500) + rows(500, 500))
    # Several of those are ready before the first is written.
    yield load('far apart', rows(10, 3000) + b'10\ta\t1\n' + rows(3001, 6000) + b'x\n')
    yield load('far apart value', rows(10, 6000) + b'x\n' + rows(10, 10))
    yield load('far apart text', rows(10, 4000) + rows(20, 20) + rows(4001, 6000))
    yield load('many', rows(10, 2509))
    yield 'together many left', simple('select count(*), min(a), max(a), sum(a) from proto_many; select b, c from proto_many where a = 1777; '
                                       "select a from proto_many where lower(b) = 'k2509'")
    yield load('binary', b'PGCOPY\n\xff\r\n\0' + pack('!ii', 0, 0) + b''.join(
        pack('!hii', 3, 4, n) + pack('!i', 1) + t + pack('!ii', 4, 1) for n, t in ((3000, b'q'), (3001, b'r'), (3000, b's'))) + pack('!h', -1), tail='binary')
    yield 'together block', simple('begin; delete from proto_many where a > 2000')
    yield load('own deleted', rows(2001, 2100))
    yield 'together savepoint', simple('savepoint s')
    yield load('own copied', rows(2101, 2110) + rows(2050, 2050))
    yield 'together back', simple('rollback to s; select count(*) from proto_many')
    yield load('own again', rows(2101, 2110))
    yield 'together commit', simple('commit; select count(*), max(a) from proto_many')
    yield 'together serializable', simple('begin isolation level serializable')
    yield load('serializable', b'5000\tv\t1\n1\tw\t1\n')
    yield 'together end', simple('rollback; create temp table proto_temp(a int primary key, b text)')
    yield load('temporary', b'1\ta\n2\tb\n1\tc\n', 'proto_temp')
    yield load('temporary value', b'1\ta\n1\tb\nx\tc\n', 'proto_temp')
    yield 'together tables', simple(
        'create table proto_child(a int references proto_many, b int default 5, unique nulls not distinct (b)); '
        'create table proto_chance(a int primary key, b float default random()); create table proto_serial(a int primary key, b serial unique); '
        'create table proto_parts(a int primary key, b text) partition by range (a); create table proto_low partition of proto_parts for values from (0) to (10); '
        'create table proto_high partition of proto_parts for values from (10) to (20); '
        'create table proto_div(a int primary key, b int); create index on proto_div((10 / b)); '
        'create table proto_log(n serial, t text); create function proto_note() returns trigger language plpgsql as '
        "$$ begin insert into proto_log(t) values (tg_when || ' ' || tg_level || ' ' || coalesce(new.a::text, '-')); return new; end $$; "
        'create table proto_after(a int primary key); create trigger r after insert on proto_after for each row execute function proto_note(); '
        'create table proto_before(a int primary key); create trigger r before insert on proto_before for each row execute function proto_note(); '
        'create function proto_even_a(int) returns bool language plpgsql as $$ begin return $1 % 2 = 0; end $$')
    yield load('foreign', b'1\t1\n2\t2\n999999\t3\n', 'proto_child')
    yield load('nulls as one', b'1\t\\N\n10\t\\N\n', 'proto_child')
    yield load('constant default', b'1\n10\n', 'proto_child(a)')
    yield load('volatile default', b'1\n2\n1\nx\n', 'proto_chance(a)')
    yield load('unused default', b'1\t1\n2\t1\n1\t1\n3\tx\n', 'proto_chance')
    yield load('sequence', b'1\n2\n1\n4\n', 'proto_serial(a)')
    yield load('sequence value', b'1\n2\n1\nx\n', 'proto_serial(a)')
    yield 'together sequence after', simple('select nextval(\'proto_serial_b_seq\')')
    yield load('partitions', b'1\ta\n11\tb\n1\tc\n', 'proto_parts')
    yield load('partition', b'1\ta\n2\tb\n1\tc\n', 'proto_low')
    yield load('outside', b'1\ta\n1\tb\n11\tc\n', 'proto_low')
    yield load('key fails', b'1\t1\n2\t0\n3\t1\n', 'proto_div')
    yield load('key fails after', b'1\t1\n1\t1\n3\t0\n', 'proto_div')
    yield load('after trigger', b'1\n2\n3\n', 'proto_after')
    yield load('after trigger same', b'4\n5\n4\n', 'proto_after')
    yield load('before trigger', b'1\n2\n3\n', 'proto_before')
    yield load('before trigger same', b'4\n5\n4\nx\n', 'proto_before')
    yield load('user filter', b'6\n7\n6\nx\n', 'proto_after', 'where proto_even_a(a)')
    yield load('filter', b'6\n7\n6\n', 'proto_after', 'where a > 6')
    yield 'together log', simple('select t from proto_log order by n; select a from proto_after order by a; select a from proto_before order by a')
    yield 'together cleanup', simple('drop table proto_child, proto_many, proto_chance, proto_serial, proto_parts, proto_div, proto_log, proto_after, proto_before, proto_temp; '
                                     'drop function proto_note(), proto_even_a(int)')


def copy_options():
    """The options of COPY in the text formats, and its WHERE clause."""
    def load(tail, data=b'', into='proto_opt'):
        return 'options %s %s' % (into, tail), simple('copy %s from stdin %s' % (into, tail)), (b'd', data), done

    yield 'options setup', simple("create domain proto_pos as int check (value > 0); create table proto_opt(a int, b text default 'dflt', c int default 7, d proto_pos); "
                                  'create table proto_gen(a int, b int generated always as (a * 2) stored, c int); create table proto_zero(a int, b serial, c text default null)')
    for options, data in [
            ('format csv, force_null (b)', b'1,"",3,\n2,,3,4\n'), ("format csv, force_not_null (b), null 'N'", b'3,N,N,5\n4,"N",N,5\n'),
            ("format csv, force_null *, null 'N'", b'5,"N",N,"N"\n'), ('format csv, force_not_null *', b'6,,3,4\n'),
            ('format csv, force_not_null *', b'6,,3,\n'), ('format csv, force_not_null (b), force_null (b)', b'7,"",3,4\n8,,3,4\n'),
            ('format csv, force_null (zz)', b''), ('format csv, force_not_null (zz)', b''), ('force_null (b)', b''), ('force_not_null (b)', b''),
            ('format csv, force_null (b), force_null (b)', b''), ('format csv, force_null (b, b)', b'9,"",3,4\n'), ('format csv, force_null b', b''),
            ("default '\\D'", b'10\t\\D\t\\D\t3\n11\t\\\\D\t3\t3\n'), ("format csv, default 'DD'", b'12,DD,DD,4\n13,"DD",1,4\n'),
            ("default '\\D'", b'\\D\tx\t1\t1\n'), ("default '\\N'", b''), ("format csv, default ''", b''), ("default E'a\\nb'", b''), ("default E'a\\tb'", b''),
            ("format csv, default 'a\"b'", b''), ("format csv, default 'a,b'", b''), ("format binary, default 'x'", b''),
            ('header match', b'a\tb\tc\td\n14\tx\t1\t1\n'), ('header match', b'a\tbb\tc\td\n14\tx\t1\t1\n'), ('header match', b'a\tb\tc\n14\tx\t1\n'),
            ('header match', b'a\t\\N\tc\td\n'), ('header match', b'a\tb\tc\td\te\n'), ('header match', b''), ('header foo', b''), ('header 2', b''), ('header 1', b'x\n'),
            ("header 'MATCH'", b'a\tb\tc\td\n'), ('header 0', b'15\tx\t1\t1\n'), ('header', b'x\n16\tx\t1\t1\n'), ("encoding 'nope'", b''), ('encoding 3', b''),
            ("encoding 'latin1'", b'17\t\xe5\t1\t1\n'), ("encoding 'utf8', encoding 'utf8'", b''), ('encoding latin1, header match', b'a\tb\tc\td\n'),
            ('on_error ignore', b'19\tx\t1\t1\nbad\tx\t1\t1\n20\tx\tbad\t1\n21\tx\t1\t-4\n22\tx\t1\n'),
            ('on_error ignore', b'19\tx\t1\t1\nbad\tx\t1\t1\n20\tx\tbad\t1\n21\tx\t1\t-4\n23\tx\t1\t1\n'),
            ('on_error ignore, log_verbosity verbose', b'24\tx\t1\t1\nbad\tx\t1\t1\n20\tx\tbad\t1\n21\tx\t1\t-4\n99999999999\tx\t1\t1\n25\tx\t1\t1\n'),
            ('on_error ignore, log_verbosity verbose, format csv', b'"b""a\nd",x,1,1\n26,x,,\n'), ('on_error ignore, log_verbosity default', b'bad\tx\t1\t1\n'),
            ('on_error ignore, log_verbosity verbose', b'x' * 150 + b'\tx\t1\t1\n'),
            ('on_error stop, log_verbosity verbose', b'bad\tx\t1\t1\n'), ('on_error foo', b''), ('on_error', b''), ("on_error 'IGNORE'", b'bad\tx\t1\t1\n'),
            ('log_verbosity foo', b''), ('log_verbosity', b''), ('log_verbosity VERBOSE', b''), ('format binary, on_error ignore', b''), ("format binary, on_error stop, delimiter 'x'", b''),
            ('reject_limit 3, on_error ignore', b''), ('on_error stop, on_error stop', b''), ('log_verbosity default, log_verbosity default', b''),
            ('freeze foo', b''), ('freeze 2', b''), ('nope 1', b''), ('nope', b''), ('', b''), ('format csv, header, header', b''), ("delimiter 'ab'", b''), ("delimiter ''", b''),
            ("delimiter 'a'", b''), ("delimiter E'\\n'", b''), ("null E'a\\nb'", b''), ("null E'a\\tb'", b''), ("format csv, quote 'ab'", b''), ("format csv, quote ','", b''),
            ("format csv, escape 'ab'", b''), ("format csv, null '\"'", b''), ('format', b''), ('format 3', b''), ('delimiter', b''), ('null', b''), ('format csv, force_quote (a)', b''),
            ("quote '\"'", b''), ("escape '\"'", b''), ("delimiter 5", b'27\n'), ("delimiter '|', null 5", b'27|5|1|1\n'), ('format csv, delimiter \'"\'', b'')]:
        yield load('(%s)' % options, data)
    for options, data in [("csv force null b force not null c", b'29,"",3,4\n'), ("csv force not null b, c", b'30,,3,4\n'), ('header', b'x\n'), ("encoding 'latin1'", b'31\t\xe5\t1\t1\n'),
                          ("delimiter as '|' null as 'x'", b'32|x|1|1\n'), ("delimiters '|'", b''), ('csv header quote as \'"\' escape as \'"\'', b'x\n'), ('header match', b''),
                          ("default 'x'", b''), ('on_error ignore', b''), ('csv csv', b'')]:
        yield load(options, data)
    for clause, data in [
            ('where a > 40', b'40\tx\t1\t1\n41\tx\t1\t1\n'), ('(format csv) where b is null', b'42,x,1,1\n43,,1,1\n'), ('csv where a = 44', b'44,x,1,1\n45,,1,1\n'),
            ('where zz > 1', b''), ('where a', b''), ('where a in (select 1)', b''), ('where sum(a) > 1', b''), ('where row_number() over () = 1', b''),
            ('where generate_series(1,2) = 1', b''), ('where 1/(a-45) > 0', b'45\tx\t1\t1\n'), ("where proto_opt.a = 46 and public.proto_opt.b = 'x'", b'46\tx\t1\t1\n'),
            ('where proto_opt is not null and $1', b''), ('where a > 1 null', b''), ('where false', b'47\tx\t1\t-1\n'), ('where proto_opt.zz = 1', b''),
            ('where current_user = session_user and random() < 2', b'48\tx\t1\t1\n')]:
        yield load(clause, data)
    yield load("where b = 'dflt' and c = 7", b'49\n', 'proto_opt(a)')
    yield load('(format csv, header match)', b'"c",a\n50,51\n', 'proto_opt(c, a)')
    yield load('(format csv, force_null (b))', b'', 'proto_opt(a)')
    yield load('(format csv, force_not_null (b))', b'', 'proto_opt(a)')
    yield load('(on_error ignore)', b'x\n52\n', 'proto_opt(d)')
    yield load('where b > 3', b'', 'proto_gen')
    yield load('where a > 1 and c > 1', b'1\t2\n2\t2\n', 'proto_gen')
    yield load('(force_null (b), format csv)', b'', 'proto_gen')
    yield load('(header match)', b'a\tc\n5\t5\n', 'proto_gen')
    yield load("(default 'D')", b'1\tD\tx\n2\t9\tx\n3\tD\t\\N\n', 'proto_zero')
    yield load("(default 'D', on_error ignore)", b'x\tD\tx\n4\tD\tx\n', 'proto_zero')
    yield load("(default 'D')", b'5\tD\tD\n', 'proto_zero')
    yield load('(on_error ignore)', b'x\n6\n', 'proto_zero(a)')
    yield load('(format csv, on_error ignore, log_verbosity verbose)', b'7,1,"a\nb"\n8,1,"a\nb"\nx,1,c\nx,1,"a\nb"\n', 'proto_zero')
    yield load('(format csv, on_error ignore, log_verbosity verbose)', b'9,1,"a\r\nb"\r\nx,1,"a\r\nb"\r\nx,1,c\r\n', 'proto_zero')
    yield load('', b'1' * 99 + b'\xc3\xa5\xc3\xa4\t1\tx\n', 'proto_zero')
    yield load('', b'10\t1\t' + b'z' * 120 + b'\tx\n', 'proto_zero')
    yield load('where a > 1', b'PGCOPY', 'proto_opt')
    yield 'options binary where', simple('copy proto_opt(a) from stdin binary where a > 60'), (b'd', b'PGCOPY\n\xff\r\n\0' + pack('!iihiihiih', 0, 0, 1, 4, 60, 1, 4, 61, -1)), done
    for tail in ("(default 'x')", '(header match)', '(on_error stop)', '(on_error ignore)', '(format csv, force_null (b))', '(format csv, force_not_null (b))', '(force_null (b))',
                 "(encoding 'sql_ascii')", "(encoding 'latin1')", '(log_verbosity verbose)', 'where a > 1', '(format csv) where a > 1', '(format csv, force_quote b)', '(format csv, force_quote (zz))',
                 '(format csv, force_quote (b, b))', '(freeze)', '(freeze false)', '(header 0)'):
        yield 'options out ' + tail, simple('copy (select * from proto_opt where a = 17) to stdout ' + tail)
        yield 'options table out ' + tail, simple('copy proto_gen to stdout ' + tail)
    yield 'options out force_quote (d)', simple('copy proto_opt(a) to stdout (format csv, force_quote (d))')
    yield 'options out euro', simple("copy (select chr(8364)) to stdout (encoding 'latin1')")
    yield 'options left', simple('select * from proto_opt order by a, b; select * from proto_gen; select * from proto_zero')
    yield 'options cleanup', simple('drop table proto_opt, proto_gen, proto_zero; drop domain proto_pos')


def transcript(conn, messages):
    for kind, body in messages:
        if kind is None:
            conn.sock.sendall(body)
        else:
            conn._send(kind, body)
    while True:
        kind, r = conn._read_message()
        if kind in ('E', 'N'):
            fields = pgclient._fields(r)
            keys = 'SCMDPWstcdn'
            if fields.get('C') == '42883' and fields.get('M', '').startswith('function ') or fields.get('C') == '42P01':
                keys += 'H'
            if fields.get('M') == 'cached plan must not change result type':
                keys += 'R'
            # A session's temporary schema has any number.
            fields['s'] = 'pg_temp' if fields.get('s', '').startswith('pg_temp_') else fields.get('s')
            yield kind + ' ' + repr({k: fields[k] for k in keys if fields.get(k) is not None})
        elif kind == 'A':
            sender = 'self' if r.int32() == conn.backend_pid else 'other'
            yield 'A %s %r %r' % (sender, r.cstring(), r.cstring())
        elif kind == 'T':
            cols = []
            for _ in range(r.int16()):
                cols.append((r.cstring(), bool(r.uint32()), r.int16(), r.uint32(), r.int16(), r.int32(), r.int16()))
            r.done()
            yield 'T ' + repr(cols)
        else:
            yield (kind + ' ' + r.body.hex()).rstrip()
        if kind == 'Z':
            break


def keyed():
    """Reads of one row by its key, prepared and as simple queries. Each statement
    runs more than once, since the server can answer the later executions in a
    shorter way."""
    def read(*values, stmt='key', formats=(), results=(), described=True):
        return together(bind(values, stmt, formats=formats, results=results), *([portal] if described else []), execute(), sync)

    def keep(sql, stmt='key', types=()):
        return (b'C', b'S' + z(stmt)), parse(sql, stmt, types), (b'D', b'S' + z(stmt)), sync

    def asked(label, sql, *values):
        """The same simple query with each of the values, and first a few times to make it known."""
        for i, value in enumerate(values[:1] * 3 + values):
            yield '%s %d %r' % (label, i, value), simple(sql % value)

    columns = ('id, big, small, name, code, fixed, ok, price, day, at, tz, u, j, js, body, r, f')
    yield 'keyed tables', simple("create table proto_key(id int primary key, big int8 unique, small int2, name text, code varchar(5), fixed char(4), "
        "ok bool, price numeric(8,2), day date, at timestamp, tz timestamptz, u uuid unique, j jsonb, js json, body bytea, r float8, f float4); "
        "insert into proto_key values (1, 9000000000, -3, 'one', 'a', 'ab', true, 12.50, '2024-02-29', '2024-02-29 12:30:01.25', "
        "'2024-02-29 12:30:00+00', '12345678-9abc-4def-9123-456789abcdef', '{\"b\": [1, null]}', '{\"b\":1}', '\\x00ff5c', 0.1, 1.5), "
        "(2, -9000000000, 32767, '', '', '', false, -0.01, '0044-03-15 BC', 'infinity', '-infinity', "
        "'00000000-0000-0000-0000-000000000000', '\"x\"', 'null', '', 'NaN', '-Infinity'); insert into proto_key(id) values (-7); "
        "create table proto_two(a int8, b text, n int, primary key (a, b)); insert into proto_two values (1,'x',10),(1,'y',11),(2,'x',null)")
    yield 'keyed keep', *keep(f'select {columns} from proto_key where id = $1')
    for value in (b'1', b'1', b'2', b'-7', b'3', b'0', b'-0', b'007', b' 1 ', b'+1', b'0x1', b'1_0', b'2147483648', b'99999999999999999999', b'1.0', b'', b'x', b'1'):
        yield 'keyed text %r' % value, read(value)
    for results in ([1], [0], [1, 0] * 8 + [1], [1, 1]):
        for value in (b'1', b'2', b'-7'):
            yield 'keyed results %r %r' % (results, value), read(value, results=results)
    for value, formats in ((pack('!i', 1), [1]), (pack('!i', -7), [1]), (pack('!i', 5), [1]), (b'\0\1', [1]), (pack('!q', 1), [1]), (b'1', [0]), (b'1', [0, 0]), (b'1', [3])):
        yield 'keyed formats %r %r' % (formats, value), read(value, formats=formats)
    yield 'keyed null', read(None)
    yield 'keyed too few', read()
    yield 'keyed too many', read(b'1', b'2')
    yield 'keyed no such statement', read(b'1', stmt='nokey')
    yield 'keyed undescribed', read(b'1', described=False)
    yield 'keyed twice', together(bind([b'1'], 'key'), execute(), sync, bind([b'2'], 'key'), execute(), sync)
    yield 'keyed second', together()
    yield 'keyed rows at a time', together(bind([b'1'], 'key'), execute(limit=1), sync)
    yield 'keyed parts', bind([b'1'], 'key'), together(portal, execute(), sync)

    yield 'keyed two', *keep('select n, b, a, n from proto_two where b = $2 and a = $1', 'two')
    for a, b in ((b'1', b'x'), (b'1', b'x'), (b'1', b'y'), (b'2', b'x'), (b'2', b'y'), (b'1', b''), (b'1', None), (None, None), (b'1', b'\xff')):
        yield 'keyed two %r %r' % (a, b), read(a, b, stmt='two')
    yield 'keyed two binary', read(pack('!q', 1), b'y', stmt='two', formats=[1], results=[1])
    yield 'keyed two mixed', read(pack('!q', 1), b'y', stmt='two', formats=[1, 0], results=[1, 0, 1, 0])
    yield 'keyed constant', *keep("select n from proto_two where a = 1 and b = $1", 'fixed')
    yield 'keyed constant first', read(b'x', stmt='fixed')
    yield 'keyed constant again', read(b'y', stmt='fixed')
    yield 'keyed uuid', *keep('select id, u from proto_key where u = $1', 'uuid')
    yield 'keyed uuid first', read(b'12345678-9abc-4def-9123-456789abcdef', stmt='uuid')
    for value in (b'{12345678-9ABC-4DEF-9123-456789ABCDEF}', b'00000000000000000000000000000000', b'nothing'):
        yield 'keyed uuid %r' % value, read(value, stmt='uuid')
    yield 'keyed uuid binary', read(bytes(16), stmt='uuid', formats=[1], results=[1])
    yield 'keyed wide', *keep('select id from proto_key where id = $1', 'wide', [20])
    for value in (b'1', b'1', b'4294967297', b'-7'):
        yield 'keyed wide %r' % value, read(value, stmt='wide')
    yield 'keyed limit', *keep('select name from proto_key where id = $1 limit $2', 'some')
    for value in (b'1', b'1', b'0', None, b'-1', b'5'):
        yield 'keyed limit %r' % value, read(b'1', value, stmt='some')
    yield 'keyed unnamed', parse('select name from proto_key where id = $1'), read(b'1', stmt='')
    yield 'keyed unnamed again', read(b'2', stmt='')

    yield from asked('asked', f'select {columns} from proto_key where id = %s', 1, 2, -7, 3, 0, 2147483648, '1.0', "'1'", 'null', '1 or id = 2', '1;', '1; select 2', 2)
    yield from asked('asked wide', 'select id, id from proto_key where big = %s', 9000000000, -9000000000, 5, 9000000000)
    yield from asked('asked uuid', "select id, u from proto_key where u = '%s'", '12345678-9abc-4def-9123-456789abcdef', '{12345678-9ABC-4DEF-9123-456789ABCDEF}',
                     '00000000000000000000000000000000', 'nothing', '')
    yield from asked('asked two', "select n, b, a, n from proto_two where b = '%s' and a = 1", 'x', 'y', '', "it''s", '\u00e9', 'x')
    yield from asked('asked limit', 'select name from proto_key where id = 1 limit %s', 1, 0, 2, 'all')
    yield from asked('asked nothing', 'select from proto_key where id = %s', 1, 3)
    yield 'asked parse', parse('select 1'), sync
    yield 'asked closes', simple(f'select {columns} from proto_key where id = 1')
    yield 'asked closed', bind([]), execute(), sync
    yield 'asked in a pipeline', parse('select 1'), bind([]), execute(), simple(f'select {columns} from proto_key where id = 1')
    yield 'asked after it', sync
    yield 'asked twice', together(simple(f'select {columns} from proto_key where id = 1'), simple(f'select {columns} from proto_key where id = 2'))
    yield 'asked second', together()

    small = 'select id, name, day, at, tz, body, r from proto_key where id = $1'
    plain = small.replace('$1', '%s')
    yield 'keyed settings', *keep(small)
    yield 'keyed settings first', read(b'1')
    for change in ("set datestyle = 'German, DMY'", "set timezone = 'Asia/Tokyo'", "set bytea_output = 'escape'", 'set extra_float_digits = 0',
                   "set default_transaction_isolation = 'serializable'", 'set default_transaction_read_only = on', "set statement_timeout = '1h'",
                   "set transaction_timeout = '1h'", 'set enable_indexscan = off', "set client_encoding = 'latin1'", 'reset client_encoding', 'reset default_transaction_read_only',
                   'reset default_transaction_isolation', 'reset transaction_timeout', 'reset enable_indexscan'):
        yield 'keyed ' + change, simple(change)
        yield 'keyed after ' + change, read(b'1')
        yield 'keyed again after ' + change, read(b'1')
        yield from asked('asked after ' + change, plain, 1, 2)
    for change in ("update proto_key set name = 'uno' where id = 1", 'begin', "update proto_key set name = 'eins' where id = 1", 'savepoint s',
                   'delete from proto_key where id = 1', 'rollback to s', 'rollback', 'delete from proto_key where id = 1', 'begin; select 1/0', 'rollback',
                   "insert into proto_key(id, name) values (1, repeat('long ', 3000))", "update proto_key set name = 'x' where id = 1",
                   'create role proto_reader', 'set role proto_reader', 'reset role', 'grant select (id, name) on proto_key to proto_reader', 'set role proto_reader',
                   'reset role', 'grant select on proto_key to proto_reader', 'set role proto_reader', 'reset role',
                   'alter table proto_key enable row level security', 'set role proto_reader', 'reset role',
                   'create policy proto_some on proto_key using (id > 1)', 'set role proto_reader', 'reset role',
                   'alter table proto_key disable row level security', "alter table proto_key add column more int default 5", 'alter table proto_key drop column more',
                   'alter table proto_key drop constraint proto_key_pkey', "insert into proto_key(id, name) values (1, 'again')",
                   "delete from proto_key where name = 'again'", 'alter table proto_key add primary key (id)',
                   'alter table proto_key alter column name type varchar(9)', 'alter table proto_key alter column name type text',
                   'alter table proto_key rename to proto_other', 'alter table proto_other rename to proto_key', 'truncate proto_key'):
        yield 'keyed ' + change, simple(change)
        yield 'keyed after ' + change, read(b'1')
        yield 'keyed again after ' + change, read(b'1')
        yield from asked('asked after ' + change, plain, 1, 2)
    yield 'keyed anew', simple("drop table proto_key; create table proto_key(id int primary key, name text)")
    yield 'keyed star', *keep('select * from proto_key where id = $1')
    yield 'keyed star first', read(b'1')
    yield 'keyed star again', read(b'1')
    yield 'keyed star column', simple('alter table proto_key add column more int default 5')
    yield 'keyed star changed', read(b'1')
    yield 'keyed end', simple('drop table proto_key, proto_two; drop role proto_reader; deallocate all')


def pipelined():
    """Many reads by key in one piece, among other messages. The answers have to
    come as if each had been sent by itself."""
    def read(value, *end, stmt='many', formats=(), results=(), described=True):
        return bind([value], stmt, formats=formats, results=results), *([portal] if described else []), execute(), *end

    def many(label, *messages, answers=1):
        """All in one piece, for which the session gets ready `answers` times."""
        yield label, together(*messages)
        for i in range(1, answers):
            yield '%s, answer %d' % (label, i + 1), together()

    def flat(reads):
        return [m for r in reads for m in r]

    flush = b'H', b''
    yield 'many tables', simple("create table proto_many(id int primary key, name text, big int8, ok bool, fixed char(4), at date); "
        "insert into proto_many select n, 'name ' || n, n * 10000000000, n % 2 = 0, 'f' || n % 9, date '2024-01-01' + n from generate_series(1, 300) n; "
        "insert into proto_many(id) values (1000); create table proto_log(n int primary key, s text); insert into proto_log values (1, 'log')")
    yield 'many keep', parse('select * from proto_many where id = $1', 'many'), sync
    yield 'many keep few', parse('select name, id from proto_many where id = $1', 'few'), sync
    yield 'many keep log', parse('select s from proto_log where n = $1', 'log'), sync
    yield 'many write', parse('insert into proto_log values ($1, $2)', 'write'), sync
    yield 'many fail', parse('select 1 / (n - 1 + $1::int) from proto_log where n = 1', 'fail'), sync
    for i in range(3):
        for stmt in ('many', 'few', 'log'):
            yield 'many warm %d %s' % (i, stmt), together(*read(b'1', sync, stmt=stmt))
    ids = [b'1', b'300', b'301', b'2', b'1000', b'0', b'-1', b'2']
    yield from many('many each with sync', *flat(read(n, sync) for n in ids), answers=len(ids))
    yield from many('many with one sync', *flat(read(n) for n in ids), sync)
    yield from many('many undescribed', *flat(read(b'%d' % (n * 7 % 320), stmt='few', described=False) for n in range(150)), sync)
    yield from many('many more than fit', *flat(read(b'%d' % (n * 11 % 320), stmt='log', described=False) for n in range(400)), sync)
    for label, bad in (('null', read(None)), ('text', read(b'x')), ('range', read(b'2147483648')), ('statement', read(b'1', stmt='none')),
                       ('values', (bind([b'1', b'2'], 'many'), execute())), ('fail', read(b'0', stmt='fail'))):
        yield from many('many bad %s with one sync' % label, *read(b'1'), *read(b'2'), *bad, *read(b'3'), sync)
        yield from many('many bad %s with syncs' % label, *read(b'1', sync), *read(b'2', sync), *bad, sync, *read(b'3', sync), answers=4)
    yield from many('many formats', *read(b'1'), *read(pack('!i', 2), formats=[1]), *read(b'3', results=[1]), *read(b'4', results=[0]),
                    *read(b'5', described=False), *read(pack('!i', 6), formats=[1], results=[1], stmt='few'), *read(b'7', results=[1, 0], stmt='few'), sync)
    yield from many('many formats, too many', *read(b'1', sync), *read(b'2', sync, results=[1, 0, 1]), *read(b'3', sync), answers=3)
    yield from many('many statements', *flat(read(b'1', stmt=s) for s in ('many', 'few', 'log', 'few')), sync)
    yield from many('many flush', *read(b'1', flush), *read(b'2', flush), *read(b'3'), flush, sync)
    yield from many('many again', *read(b'1'), execute(), *read(b'2'), portal, execute(), sync)
    yield from many('many rows at a time', bind([b'1'], 'many'), execute(limit=1), execute(), *read(b'2'), sync)
    yield from many('many portals', bind([b'1'], 'many', portal='p'), *read(b'2'), execute('p'), bind([b'3'], 'many', portal='p2'), (b'C', b'Pp2\0'), execute('p2'), sync)
    yield from many('many portals after', *read(b'2', sync), execute('p'), sync, execute(), sync, answers=3)
    yield from many('many closed', *read(b'1'), (b'C', b'P\0'), *read(b'2'), (b'C', b'Slog\0'), *read(b'1', stmt='log'), sync)
    yield 'many keep log again', parse('select s from proto_log where n = $1', 'log'), sync
    for i in range(2):
        yield 'many log again %d' % i, together(*read(b'1', sync, stmt='log'))
    yield from many('many sees its write', *read(b'2', stmt='log'), bind([b'2', b'two'], 'write'), execute(), *read(b'2', stmt='log'), sync)
    yield from many('many takes it back', *read(b'2', stmt='log'), bind([b'3', b'three'], 'write'), execute(), *read(b'3', stmt='log'), *read(b'0', stmt='fail'), sync,
                    *read(b'3', sync, stmt='log'), answers=2)
    yield from many('many in a transaction', *read(b'1'), simple('begin'), *read(b'1', sync), *read(b'0', sync, stmt='fail'), *read(b'1', sync), simple('rollback'),
                    *read(b'1', sync), answers=6)
    yield 'many columns', parse('select * from proto_log where n = $1', 'star'), sync
    for i in range(2):
        yield 'many columns %d' % i, together(*read(b'1', sync, stmt='star'))
    yield from many('many change the table', *read(b'1', sync, stmt='star'), simple('alter table proto_log add column more int default 5'), *read(b'1', sync, stmt='star'),
                    *read(b'1', sync, stmt='log'), answers=4)
    yield from many('many add to the end', *read(b'1'), parse('select name from proto_many where id = $1', 'few'), *read(b'1'), sync)

    ask = 'select name, big from proto_many where id = %s'
    for i in range(3):
        yield 'many asked %d' % i, simple(ask % 1)
    yield from many('many simple', *(simple(ask % n) for n in (1, 2, 300, 301, 0, 5)), answers=6)
    yield from many('many simple and others', simple(ask % 1), simple(ask % "'2'"), simple(ask % 3), simple(ask % 'x'), simple(ask % 4), simple('select'), simple(ask % 5),
                    simple(ask % 6 + ';'), simple(ask % 3000000000), simple(''), simple(ask % 7), answers=11)
    yield from many('many simple in a transaction', simple(ask % 1), simple('begin'), simple(ask % 2), simple(ask % 'x'), simple(ask % 3), simple('rollback'), simple(ask % 4), answers=7)
    yield 'many unnamed', parse('select name from proto_many where id = $1'), sync
    for i in range(3):
        yield 'many unnamed %d' % i, together(*read(b'1', sync, stmt=''))
    yield from many('many simple drop the unnamed', *read(b'1', sync, stmt=''), simple(ask % 1), *read(b'2', sync, stmt=''), *read(b'2', sync), answers=4)
    # Pieces that end inside of a message.
    whole = b''.join(together(*read(n, sync))[1] for n in ids[:3])
    for at in (1, 4, 7, 30, len(whole) // 3, len(whole) // 3 + 1, len(whole) // 2, len(whole) - 1):
        yield 'many cut at %d' % at, (None, whole[:at]), (None, whole[at:])
        yield 'many cut at %d, answer 2' % at, together()
        yield 'many cut at %d, answer 3' % at, together()
    yield 'many end', simple('drop table proto_many, proto_log; deallocate all')


def disconnect(port):
    """Terminate during COPY must undo even records in earlier packets."""
    with pgclient.connect('127.0.0.1', port) as c:
        c._send(*simple('copy proto_data from stdin'))
        kind, _ = c._read_message()
        assert kind == 'G'
        c._send(b'd', b'9\tdiscard\n')
        c._send(b'X', b'')
        # Wait until this backend has processed Terminate. The next transcript
        # checks that row 9 was rolled back.
        while c.sock.recv(4096):
            pass
    return 'disconnected'


def startup_zone(port):
    lines = []
    with pgclient.connect('127.0.0.1', port, TimeZone='Europe/Stockholm') as c:
        lines.append('TimeZone ' + c.parameters.get('TimeZone', '?'))
        for sql in ("show timezone", "set timezone = 'Asia/Tokyo'", "reset timezone", "show timezone",
                    "set timezone = 'Asia/Tokyo'", "reset all", "show timezone",
                    "set timezone = 'Asia/Tokyo'", "set timezone to default", "show timezone"):
            lines.extend(transcript(c, [simple(sql)]))
    return lines


def startup_settings(port):
    lines = []
    show = simple("show transaction_isolation; show search_path; show application_name; show statement_timeout")
    for params in (
            dict(options=r'-c default_transaction_isolation=serializable'),
            dict(options=r'-c default_transaction_isolation=repeatable\ read --search-path=a,b -cstatement_timeout=5s'),
            dict(options='-c search_path=a -c search_path=b -c application_name=x', application_name='y'),
            dict(options='-c application_name=x -c default_transaction_read_only=on -c intervalstyle=iso_8601'),
            dict(default_transaction_isolation='serializable', Search_Path='c'),
            dict(options=''), dict(options='-c nosuch=1'), dict(nosuch='1'),
            dict(options='-c search_path'), dict(options='--foo'), dict(options='-c statement_timeout=abc'),
            dict(TimeZone='Nowhere/Land')):
        lines.append(repr(params))
        try:
            with pgclient.connect('127.0.0.1', port, **params) as c:
                lines.append(repr([c.parameters.get(k) for k in (
                    'application_name', 'IntervalStyle', 'default_transaction_read_only')]))
                lines.extend(transcript(c, [show]))
                lines.extend(transcript(c, [simple('set search_path = z; reset search_path; show search_path; '
                                                   'reset all; show search_path')]))
        except pgclient.ServerError as e:
            lines.append(str(e))
    return lines


def own_types():
    """Binary parameters of the types that a user defines, and portals run again."""
    row = pack('!iIiiIi', 2, 23, 4, 7, 25, 3) + b'abc'

    def array(of, *items):
        return pack('!iiIii', 1, 0, of, len(items), 1) + b''.join(pack('!i', len(i)) + i for i in items)
    yield 'own types', simple("create type proto_row as (a int, b text); create type proto_mood as enum ('sad', 'ok'); "
                              "create domain proto_small as int check (value < 5); create type proto_in as (r proto_row, m proto_mood[]); "
                              "create type proto_span as range (subtype = proto_mood); create table proto_own(m proto_mood[], r proto_row[], d proto_small[])")
    # An element type of 10000 or more is not compared with the right one.
    other = 99999
    yield 'own arrays', parse('insert into proto_own values ($1, $2, $3) returning m::text, r::text, d::text'), \
        bind([array(other, b'ok', b'sad'), array(other, row), array(other, pack('!i', 3))], formats=[1]), execute(), sync
    yield 'own arrays stored', simple('select m::text, r::text, d::text, m[1]::text, (r[1]).b, array_length(m, 1) from proto_own')
    yield 'own binary nested', parse('select $1::proto_in::text'), bind([pack('!iIi', 2, other, len(row)) + row
        + pack('!Ii', other, len(array(other, b'ok'))) + array(other, b'ok')], formats=[1]), execute(), sync
    yield 'own binary range', parse('select $1::proto_span::text'), bind([b'\6' + pack('!i', 3) + b'sad' + pack('!i', 2) + b'ok'], formats=[1]), execute(), sync
    yield 'own types cleanup', simple('drop table proto_own; drop type proto_span; drop type proto_in; drop domain proto_small; drop type proto_mood; drop type proto_row')
    yield 'vectors', parse("select '1 2'::int2vector, '3 4'::oidvector, $1::int2vector, $2::oidvector"), \
        bind([pack('!iiIiiihih', 1, 0, 21, 2, 0, 2, 5, 2, 6), pack('!iiIiiiI', 1, 0, 26, 1, 0, 4, 7)], formats=[1], results=[1]), execute(), sync
    yield 'portal table', simple('create table proto_run(a int)')
    yield 'run an insert again', parse('insert into proto_run values (1)'), bind(portal='x', results=[1, 1, 1]), execute('x'), execute('x'), sync
    yield 'run a returning again', parse('insert into proto_run values (2), (3), (4) returning a'), bind(portal='x'), \
        execute('x', 1), execute('x', 1), execute('x'), execute('x'), sync
    yield 'rows of portals', simple('table proto_run')
    yield 'execute before prepare', parse('execute proto_later'), sync
    yield 'execute later', simple('prepare proto_later as select 5 as five')
    yield 'execute now', parse('execute proto_later'), bind(), portal, execute(), sync
    yield 'execute with too much', simple('execute proto_later(1, 2)')
    yield 'deallocate later', simple('deallocate proto_later')
    # The statements up to Sync are one transaction, which these see or not.
    yield 'pipeline lock', parse('insert into proto_run values (5)'), bind(), execute(), parse('lock table proto_run'), bind(), execute(), sync
    yield 'pipeline cursor', parse('insert into proto_run values (6)'), bind(), execute(), \
        parse('declare proto_c cursor for select 1'), bind(), execute(), sync
    yield 'pipeline vacuum', parse('insert into proto_run values (7)'), bind(), execute(), parse('vacuum proto_run'), bind(), execute(), sync
    yield 'pipeline database', parse('insert into proto_run values (8)'), bind(), execute(), parse('create database proto_db'), bind(), execute(), sync
    yield 'pipeline index', parse('insert into proto_run values (9)'), bind(), execute(), \
        parse('create index concurrently on proto_run(a)'), bind(), execute(), sync
    yield 'pipeline rows', simple('select a from proto_run order by a')
    yield 'lock in a block of code', simple("do $$ begin lock table proto_run in share mode; end $$")
    yield 'lock among statements', simple('lock table proto_run; select 1')
    yield 'lock alone', simple('lock table proto_run')
    yield 'portal cleanup', simple('drop table proto_run')


def told(conn, messages, lines):
    """Adds the transcript to `lines`, and says how far it came if the server stops answering."""
    try:
        for line in transcript(conn, messages):
            lines.append(line)
    except (OSError, pgclient.ProtocolError):
        print('no more after:', *lines[-6:], sep='\n  ', file=sys.stderr)
        raise


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--port', type=int, default=os.environ.get('RATTLEDB_PORT', '47351'),
                        help='port of a running disposable rattled --data cluster or PostgreSQL reference')
    parser.add_argument('--record', action='store_true')
    args = parser.parse_args()
    path = Path(__file__).with_suffix('.out')
    lines = []
    with pgclient.connect('127.0.0.1', args.port, timeout=60.0) as c:
        if args.record and 'rattleDB' in c.parameters['server_version']:
            parser.error('record only against PostgreSQL')
        c.query('drop table if exists proto_data')
        for label, *messages in cases():
            lines.append('-- ' + label)
            if messages == [None]:
                lines.append(disconnect(args.port))
            elif messages == ['startup timezone']:
                lines.extend(startup_zone(args.port))
            elif messages == ['startup settings']:
                lines.extend(startup_settings(args.port))
            else:
                told(c, messages, lines)
    # A session of its own, since one that has had temporary tables runs all in the usual way.
    with pgclient.connect('127.0.0.1', args.port, timeout=60.0) as c:
        c.query('drop table if exists proto_key, proto_two; drop role if exists proto_reader')
        for label, *messages in keyed():
            lines.append('-- ' + label)
            told(c, messages, lines)
    with pgclient.connect('127.0.0.1', args.port, timeout=60.0) as c:
        c.query('drop table if exists proto_many, proto_log')
        for label, *messages in pipelined():
            lines.append('-- ' + label)
            told(c, messages, lines)
    actual = '\n'.join(lines) + '\n'
    if args.record:
        path.write_text(actual, encoding='utf8', newline='\n')
    elif actual != path.read_text(encoding='utf8'):
        print('\n'.join(difflib.unified_diff(path.read_text().splitlines(), lines, lineterm='')))
        raise SystemExit(1)
    print(sum(1 for _ in (*cases(), *keyed(), *pipelined())), 'transcripts', 'recorded' if args.record else 'passed')


if __name__ == '__main__':
    main()
