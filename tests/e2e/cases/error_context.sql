create function jc(x text) returns jsonb language plpgsql as $$ begin return x::jsonb; end $$;
select jc('{"a":');
create function jd(x text) returns text language plpgsql as $$ declare d text; c text; v jsonb; begin v := x; return 'ok'; exception when others then get stacked diagnostics d = pg_exception_detail, c = pg_exception_context; return d || '|' || c; end $$;
select jd('{"a":'), jd('1');
create function je(x text) returns text language plpgsql as $$ declare d text; c text; begin begin perform jc(x); exception when others then get stacked diagnostics d = pg_exception_detail; return d; end; return 'ok'; end $$;
select je('{"a":'), je('{}');
select * from pg_input_error_info('{"a":','json');
drop function jc, jd, je;
