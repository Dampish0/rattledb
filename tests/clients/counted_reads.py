"""What other sessions see of reads by key. The server tells it later than the
answers, or in a shorter way, but it has to be right in the end."""
import os
from pathlib import Path
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'e2e'))
import pgclient
from protocol import bind, execute, parse, simple, sync, together, transcript

addr = ('127.0.0.1', int(sys.argv[1] if len(sys.argv) > 1 else os.environ.get('RATTLEDB_PORT', '47351')))


def one(c, sql):
    result = c.query(sql)[0]
    assert not result.error, result.error
    return result.rows[0] if result.rows else None


def until(c, sql, wanted, seconds=12):
    """PostgreSQL's sessions, too, tell their counts up to ten seconds later."""
    end = time.monotonic() + seconds
    while (got := one(c, sql)) != wanted:
        assert time.monotonic() < end, (sql, got, wanted)
        time.sleep(0.05)


def read(c, *values, stmt='key'):
    lines = list(transcript(c, [together(*(m for v in values for m in (bind([v], stmt), execute())), sync)]))
    assert lines[-1] == 'Z 49' and not any(l.startswith('E') for l in lines), lines


with pgclient.connect(*addr) as a, pgclient.connect(*addr) as b:
    b.query('drop table if exists counted_a, counted_b')
    b.query("create table counted_a(id int primary key, s text); insert into counted_a select n, 'x' from generate_series(1, 100) n; "
            'create table counted_b(id int primary key, s text); insert into counted_b values (1)')
    oid, index = one(b, "select 'counted_a'::regclass::oid, 'counted_a_pkey'::regclass::oid")
    for name, table in (('key', 'counted_a'), ('other', 'counted_b')):
        list(transcript(a, [parse('select s from %s where id = $1' % table, name), sync]))
    counts = 'select idx_scan, idx_tup_fetch from pg_stat_user_tables where relname = '
    try:
        # One by one, many at a time, those without a row, and two tables in turn.
        for _ in range(20):
            read(a, b'1')
        read(a, *(b'%d' % n for n in range(1, 121)))
        until(b, counts + "'counted_a'", ['140', '120'])
        for _ in range(5):
            read(a, b'7')
            read(a, b'1', b'2', stmt='other')
        until(b, counts + "'counted_a'", ['145', '125'])
        until(b, counts + "'counted_b'", ['10', '5'])
        assert one(b, 'select idx_scan, idx_tup_read, idx_tup_fetch from pg_stat_user_indexes where indexrelid = ' + index) == ['145', '125', '125']

        seen = 'select state, query, query_start = state_change or state_change > query_start, extract(epoch from state_change) from pg_stat_activity where pid = %d' % a.backend_pid
        last = 0.0
        for stmt, table in (('key', 'counted_a'), ('key', 'counted_a'), ('key', 'counted_a'), ('other', 'counted_b'), ('key', 'counted_a')):
            time.sleep(0.02)
            read(a, b'1', stmt=stmt)
            state, query, order, changed = one(b, seen)
            assert (state, query, order) == ('idle', 'select s from %s where id = $1' % table, 't'), (state, query, order)
            assert float(changed) > last, (changed, last)
            last = float(changed)
        assert one(a, "select 'mine'") == ['mine']
        assert one(b, seen)[1] == "select 'mine'"
        read(a, b'1')
        a.query('begin')
        assert one(b, seen)[:2] == ['idle in transaction', 'begin']
        a.query('rollback')

        # A table that somebody drops takes its counts with it.
        read(a, b'1')
        read(a, b'2')
        b.query('drop table counted_a')
        a.query('select 1')
        time.sleep(0.1)
        assert one(b, 'select pg_stat_get_numscans(%s), pg_stat_get_numscans(%s)' % (oid, index)) == ['0', '0']
        # Reads after a reset count.
        read(a, b'1', stmt='other')
        a.query('select pg_stat_force_next_flush()')
        a.query('select pg_stat_reset()')
        read(a, b'1', stmt='other')
        a.query('select 1')
        until(b, counts + "'counted_b'", ['1', '1'])
        # And a session that ends tells the rest.
        for _ in range(3):
            read(a, b'1', stmt='other')
    finally:
        a.close()
    until(b, counts + "'counted_b'", ['4', '4'])
    b.query('drop table if exists counted_a, counted_b')
print('counted reads passed')

import listed_reads
listed_reads.main(addr)

import shared_reads
shared_reads.main(addr)
