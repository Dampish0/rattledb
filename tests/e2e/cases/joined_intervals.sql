-- Intervals written without spaces.
select '1y2mon3d'::interval, '1y2mon3d4h5m6s'::interval, '2d12:30'::interval, '1y2'::interval;
select '3h30m'::interval, '-1d2h'::interval, '1.5h20s'::interval, '1d2h ago'::interval;
select '1h2h'::interval;
select '1y2x'::interval;
select '1d2x3'::interval;
select 'y1'::interval;
select interval '1d2h3m' hour, interval '1y2mon' year;
select 'P1Y2M'::interval, 'P1DT2H3M'::interval, 'PT5M'::interval;
select '10ms5us'::interval;
select '10ms 5us'::interval, '1s5us'::interval, '1dec2y'::interval;
-- Object numbers in C's notations.
select '0x1F'::oid, '0X1f'::oid, '010'::oid, '-010'::oid, '-1'::oid, '+7'::oid, ' 12 '::oid, '0'::oid;
select '08'::oid;
select '0x'::oid;
select '0o17'::oid;
select '0x1FFFFFFFF'::oid;
select '-2147483649'::oid;
