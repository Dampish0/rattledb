"""Reads by a list of keys, as in `WHERE id = ANY ($1)`. From the second time on
the server reads them in a shorter way. That has to give just what the first
time gave, in the same order, and count as much."""
import os
from pathlib import Path
import random
from struct import pack
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'e2e'))
import pgclient
from protocol import bind, execute, parse, portal, simple, sync, together, transcript

SIZES = {21: ('h', 2, 1005), 23: ('i', 4, 1007), 20: ('q', 8, 1016)}


def one(c, sql):
    return c.query(sql)[0].rows[0]


def array(oid, keys, binary):
    """The value of a parameter: an array of these numbers and None."""
    if keys is None:
        return None
    if not binary:
        return ('{%s}' % ','.join('NULL' if k is None else str(k) for k in keys)).encode()
    fmt, size, _ = SIZES[oid]
    head = pack('!iii', 1, None in keys, oid) + pack('!ii', len(keys), 1) if keys else pack('!iii', 0, 0, oid)
    return head + b''.join(pack('!i', -1) if k is None else pack('!i' + fmt, size, k) for k in keys)


def answer(c, *messages):
    return [line for line in transcript(c, [together(*messages), sync])]


def same(c, sql, types, values, formats=(), results=()):
    """The answers of the usual way and of the short one, for each of `values`."""
    list(transcript(c, [parse(sql, 'kept', types), sync]))
    list(transcript(c, [together(bind(values[0], 'kept', formats=formats, results=results), portal, execute()), sync]))
    for given in values:
        run = bind(given, 'kept', formats=formats, results=results), portal, execute()
        short = answer(c, *run)
        list(transcript(c, [parse(sql, 'fresh', types), sync]))
        usual = answer(c, *(bind(given, 'fresh', formats=formats, results=results), portal, execute()))
        assert short == usual, (sql, types, given, short[:6], usual[:6])
        list(transcript(c, [(b'C', b'Sfresh\0'), sync]))
    list(transcript(c, [(b'C', b'Skept\0'), sync]))


def main(addr):
    with pgclient.connect(*addr) as a, pgclient.connect(*addr) as b:
        b.query('drop table if exists listed, listed_small; drop role if exists listed_role')
        # Stored in another order than that of the keys, with changes and gaps.
        b.query("create table listed(id int primary key, two int2 unique, wide int8 unique, s text, gone int, n numeric, d date, b bool);"
                "insert into listed select k, k - 2000, k * 10000000000, case when k % 7 = 0 then null else repeat('v' || k, k % 5) end, 1, k / 8.0, "
                "date '2020-01-01' + k, k % 2 = 0 from (select n * 1237 % 4001 as k from generate_series(0, 4000) n) x;"
                "alter table listed drop column gone; alter table listed add column late int default 42;"
                "update listed set s = 'new' where id % 11 = 0; delete from listed where id % 13 = 0")
        b.query('create table listed_small(id int primary key); insert into listed_small values (3), (1), (2)')
        rng = random.Random(53)
        columns = 'id, s, late, n, d, b, two, wide'
        for column, scale, shift in (('id', 1, 0), ('two', 1, -2000), ('wide', 10000000000, 0)):
            for oid, (_, size, of) in SIZES.items():
                limit = 1 << (size * 8 - 1)
                def fits(keys):
                    return [k for k in keys if k is None or -limit <= k < limit]
                lists = [fits([k * scale + shift for k in rng.sample(range(-50, 4100), many)]) for many in (1, 2, 9, 100, 250, 300, 700, 1500)]
                lists += [[], None, [None], fits([scale, None, scale, 2 * scale]), [limit - 1, -limit, 1]]
                for binary in (0, 1):
                    values = [[array(oid, keys, binary)] for keys in lists]
                    same(a, 'select %s from listed where %s = any ($1)' % (columns, column), [of], values, [binary], [binary])
        for types in ([23, 23, 23], [20, 21, 23]):
            values = [[b'5', b'3', b'4'], [b'3', None, b'3'], [None, None, None], [b'4000', b'-1', b'0']]
            same(a, 'select id, s from listed where id in ($1, $2, $3)', types, values)
            same(a, 'select id, s from listed where id in ($1, 17, $2, $3)', types, values)
        same(a, 'select * from listed_small where id = any ($1)', [1007], [[b'{1,2,3,4}'], [b'{ 1, 2}'], [b'{{1,2},{3,4}}'], [b'[2:3]={1,2}'], [b'{"1"}']])
        for sql in ('select id from listed where not id = any ($1) and id < 5', 'select id from listed where id = any ($1) limit 2',
                    'select id from listed where id = any ($1) order by id desc', 'select count(*) from listed where id = any ($1)',
                    'select id + 1 from listed where id = any ($1)', 'select id from listed where id = any ($1) and b',
                    'select id, ctid from listed where id = any ($1)', 'select id from listed where id = any ($1) for share'):
            same(a, sql, [1007], [[b'{5,3,9,2}'], [b'{1,1}'], [b'{}']])
        # Values that aren't arrays are refused as ever.
        for bad in (b'', b'{', b'{x}', b'{1,}', b'{99999999999}'):
            same(a, 'select id from listed where id = any ($1)', [1007], [[b'{1}'], [bad]])

        # Simple queries that differ in the numbers only.
        def rows(sql):
            r = a.query(sql)[0]
            return r.rows, r.tag
        for keys in ('9,3,5', '5,3,9', '13,26,1', '4000,1,1', '2,1,99999'):
            got = rows('select id, s from listed where id in (%s)' % keys)
            assert got == rows('select id, s from listed where id in (%s) and true or false' % keys), (keys, got)

        # A transaction sees its own changes, and others when they are done.
        list(transcript(a, [parse('select id, late from listed where id = any ($1)', 'kept', [1007]), sync]))
        def read(c, keys):
            return [l for l in answer(c, bind([array(23, keys, 1)], 'kept', formats=[1]), execute()) if l[0] in 'DE']
        before = [read(a, [1, 2, 3]) for _ in range(3)]
        assert before[0] == before[1] == before[2] and len(before[0]) == 3, before
        a.query('begin')
        a.query('update listed set late = 1 where id = 2; delete from listed where id = 3')
        changed = read(a, [1, 2, 3])
        assert len(changed) == 2 and changed == read(a, [1, 2, 3]) and changed != before[0][:2], changed
        a.query('rollback')
        assert read(a, [1, 2, 3]) == before[0]
        b.query('delete from listed where id = 3')
        assert read(a, [1, 2, 3]) == [l for l in before[0] if l in read(a, [1, 2])]

        # One scan for each list, and as many rows as there were.
        counts = "select idx_scan, idx_tup_fetch from pg_stat_user_tables where relname = 'listed'"
        a.query('select pg_stat_force_next_flush()'); a.query('select 1')
        scans, found = (int(n) for n in one(b, counts))
        for _ in range(10):
            read(a, [1, 2, 4, 5, 13])
        end = time.monotonic() + 12
        while one(b, counts) != [str(scans + 10), str(found + 40)]:
            assert time.monotonic() < end, (scans, found, one(b, counts))
            time.sleep(0.05)

        # Row security and rights hold for whoever reads.
        b.query('create role listed_role; grant select on listed to listed_role; alter table listed enable row level security; '
                'create policy p on listed to listed_role using (id % 2 = 0)')
        a.query('set role listed_role')
        for _ in range(3):
            assert len(read(a, [1, 2, 4, 5])) == 2
        b.query('revoke select on listed from listed_role')
        for _ in range(2):
            assert read(a, [1, 2])[0][0] == 'E'
        a.query('reset role')
        assert len(read(a, [1, 2, 4, 5])) == 4
        b.query('drop table listed, listed_small; drop role listed_role')
    print('listed reads passed')


if __name__ == '__main__':
    main(('127.0.0.1', int(sys.argv[1] if len(sys.argv) > 1 else os.environ.get('RATTLEDB_PORT', '47351'))))
