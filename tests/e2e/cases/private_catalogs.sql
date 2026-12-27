-- Catalogs that hold secrets are not for ordinary roles.
-- setup
DROP ROLE IF EXISTS sr_private;
create role sr_private;
set role sr_private;
select count(*) >= 0 from pg_statistic;
select count(*) >= 0 from pg_statistic_ext_data;
select count(*) >= 0 from pg_user_mapping;
select count(*) >= 0 from pg_config;
select count(*) >= 0 from pg_file_settings;
select count(*) >= 0 from pg_hba_file_rules;
select count(*) >= 0 from pg_ident_file_mappings;
select count(*) >= 0 from pg_replication_origin_status;
select count(*) >= 0 from information_schema.transforms;
select count(*) >= 0 from information_schema._pg_foreign_servers;
select count(*) >= 0 from pg_stats;
select count(*) >= 0 from pg_stats_ext;
select count(*) >= 0 from pg_user_mappings;
select count(*) >= 0 from pg_subscription;
select count(subname) >= 0 from pg_subscription;
select count(subconninfo) >= 0 from pg_subscription;
select count(*) >= 0 from information_schema.foreign_servers;
-- multi
reset role; grant pg_read_all_data to sr_private; set role sr_private;
-- end
select count(*) >= 0 from pg_statistic;
select count(*) >= 0 from pg_authid;
-- multi
reset role; drop role sr_private;
-- end
