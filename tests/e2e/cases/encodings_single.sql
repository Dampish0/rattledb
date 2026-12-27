-- Encodings with one byte for a character.
-- setup
create table charset_t (name text primary key);
insert into charset_t select unnest('{latin1,latin2,latin3,latin4,latin5,latin6,latin7,latin8,latin9,latin10,win1256,win1258,win866,win874,koi8r,win1251,win1252,iso_8859_5,iso_8859_6,iso_8859_7,iso_8859_8,win1250,win1253,win1254,win1255,win1257,koi8u}'::text[]);
create function charset_from(b int, name text) returns text language plpgsql immutable as $$
begin return convert_from(set_byte('\x00', 0, b), name); exception when untranslatable_character then return '?'; end $$;
create function charset_direct(b int, f text, t text) returns text language plpgsql immutable as $$
begin return encode(convert(set_byte('\x00', 0, b), f, t), 'hex'); exception when untranslatable_character then return '?'; end $$;

-- names and numbers
select n, pg_encoding_to_char(n), pg_encoding_max_length(n) from generate_series(-1, 42) n;
select n, pg_char_to_encoding(n) from unnest('{abc,alt,tcvn,vscii,win,koi8,windows-1252,Win1252,ISO 8859-15,iso885916,cp1252,windows950,mskanji,euc-jp,gb18030,tis620,"",ascii}'::text[]) n;
select oid, conname, conforencoding, contoencoding, condefault from pg_conversion
  where pg_encoding_max_length(conforencoding) = 1 and (pg_encoding_max_length(contoencoding) = 1 or contoencoding = 6)
     or conforencoding = 6 and pg_encoding_max_length(contoencoding) = 1 order by oid;

-- every character of every encoding, there and back
select string_agg(charset_from(b, 'latin1'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'latin2'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'latin3'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'latin4'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'latin5'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'latin6'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'latin7'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'latin8'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'latin9'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'latin10'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'win1256'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'win1258'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'win866'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'win874'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'koi8r'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'win1251'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'win1252'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'iso_8859_5'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'iso_8859_6'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'iso_8859_7'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'iso_8859_8'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'win1250'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'win1253'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'win1254'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'win1255'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'win1257'), '' order by b) from generate_series(128, 255) b;
select string_agg(charset_from(b, 'koi8u'), '' order by b) from generate_series(128, 255) b;
select name, count(*) from charset_t, generate_series(1, 255) b
  where charset_from(b, name) <> '?' and convert_to(charset_from(b, name), name) = set_byte('\x00', 0, b) group by name order by name;

-- the pairs that PostgreSQL converts directly
select string_agg(charset_direct(b, 'ISO_8859_5', 'KOI8R'), '' order by b) from generate_series(1, 255) b;
select string_agg(charset_direct(b, 'ISO_8859_5', 'WIN1251'), '' order by b) from generate_series(1, 255) b;
select string_agg(charset_direct(b, 'ISO_8859_5', 'WIN866'), '' order by b) from generate_series(1, 255) b;
select string_agg(charset_direct(b, 'KOI8R', 'ISO_8859_5'), '' order by b) from generate_series(1, 255) b;
select string_agg(charset_direct(b, 'KOI8R', 'WIN1251'), '' order by b) from generate_series(1, 255) b;
select string_agg(charset_direct(b, 'KOI8R', 'WIN866'), '' order by b) from generate_series(1, 255) b;
select string_agg(charset_direct(b, 'LATIN2', 'WIN1250'), '' order by b) from generate_series(1, 255) b;
select string_agg(charset_direct(b, 'WIN1250', 'LATIN2'), '' order by b) from generate_series(1, 255) b;
select string_agg(charset_direct(b, 'WIN1251', 'ISO_8859_5'), '' order by b) from generate_series(1, 255) b;
select string_agg(charset_direct(b, 'WIN1251', 'KOI8R'), '' order by b) from generate_series(1, 255) b;
select string_agg(charset_direct(b, 'WIN1251', 'WIN866'), '' order by b) from generate_series(1, 255) b;
select string_agg(charset_direct(b, 'WIN866', 'ISO_8859_5'), '' order by b) from generate_series(1, 255) b;
select string_agg(charset_direct(b, 'WIN866', 'KOI8R'), '' order by b) from generate_series(1, 255) b;
select string_agg(charset_direct(b, 'WIN866', 'WIN1251'), '' order by b) from generate_series(1, 255) b;
select convert('\xe9', 'latin2', 'win1252');
select convert('\xe9', 'latin1', 'win1252');
select convert('\x81', 'win1252', 'win1252'), convert('\x81', 'win1252', 'sql_ascii'), convert('\x81', 'sql_ascii', 'win1252');

-- errors
select convert_from('\x4181', 'win1252');
select convert('\x81', 'win1252', 'utf8');
select convert_from('\x4100', 'win1252');
select convert('\x4100', 'win1252', 'win1252');
select convert('\x4100', 'sql_ascii', 'win1252');
select convert_to('ж', 'win1252');
select convert_to('a😀', 'koi8r');
select convert_from('\xff', 'iso_8859_6');

-- length of bytes in an encoding
select length('\xc3a9'::bytea, 'UTF8'), length('\xc3a9'::bytea, 'WIN1252'), length('\x81'::bytea, 'win1252'), length('\x'::bytea, 'utf8'), length('\xff'::bytea, 'sql_ascii');
select length('\xc3'::bytea, 'UTF8');
select length('\x4100'::bytea, 'win1252');
select length('\xc3'::bytea, 'nope');
select length(null::bytea, 'nope');

-- the setting
set client_encoding = 'windows-1252';
show client_encoding;
select 'é', length('é'), pg_client_encoding();
select 'ě' as "ě";
select chr(1078);
select 'Á';
select 1;
set client_encoding = 'cp1252';
set client_encoding = 'MULE_INTERNAL';
reset client_encoding;
set names 'latin2';
show client_encoding;
set names default;
select set_config('client_encoding', 'koi8', false);
reset client_encoding;

-- cleanup
drop function charset_from, charset_direct;
drop table charset_t;
