# Roles and privileges

## Getting started

The bootstrap login is `rattledb` (OID 10). The historical replication
login `postgres` maps to the same administrator. Protect **both** names
in [HBA](auth.md). Without HBA, a client can claim either name.
There is one physical database, so its ACL applies to every startup
database alias. Use a protected transport such as [native TLS](tls.md).

```sql
CREATE ROLE reporting;
CREATE USER analyst CONNECTION LIMIT 3;
GRANT reporting TO analyst;
CREATE USER trainee IN ROLE reporting;
CREATE SCHEMA inventory;
GRANT USAGE ON SCHEMA inventory TO reporting;
GRANT SELECT ON ALL TABLES IN SCHEMA inventory TO reporting;
ALTER DEFAULT PRIVILEGES IN SCHEMA inventory
  GRANT SELECT ON TABLES TO reporting;
ALTER ROLE analyst SET search_path = inventory, public;
```

Use `\password analyst` in psql to provision the password. SQL PASSWORD
and ENCRYPTED PASSWORD also accept ordinary strings or PostgreSQL SCRAM
verifiers. A fresh salt and 4,096 iterations protect server-hashed passwords.
NULL clears a password. Protect catalog pages, WAL, backups and role dumps
as secrets. Avoid including plaintext credentials in SQL files or routine
bodies. The server stores routine source for introspection.

LOGIN, SUPERUSER, CREATEDB, CREATEROLE, INHERIT, REPLICATION and BYPASSRLS
have corresponding NO forms. CREATE USER implies LOGIN. VALID UNTIL
applies to password checks. CONNECTION LIMIT counts ordinary sessions
per catalog OID and exempts superusers. Role defaults apply at login.
The users file overrides the verifier and can bootstrap file-only users.
See [authentication](auth.md) for precedence and mock exchanges.

## Predefined roles

Every cluster has PostgreSQL's 15 predefined roles, with its OIDs. They
can't be altered or dropped. What they allow follows INHERIT.

| Role | Allows |
|---|---|
| `pg_read_all_data` | SELECT on every table, view and sequence, USAGE of every schema |
| `pg_write_all_data` | INSERT, UPDATE and DELETE on every table, UPDATE of sequences, USAGE of schemas; not on system catalogs |
| `pg_maintain` | VACUUM, ANALYZE, CLUSTER, REINDEX, REFRESH MATERIALIZED VIEW and LOCK TABLE on every table |
| `pg_read_server_files` | [`COPY ... FROM 'file'`](protocol.md#server-files) |
| `pg_write_server_files` | `COPY ... TO 'file'` |
| `pg_read_all_settings` | parameters that only a superuser sees, such as `data_directory` |
| `pg_read_all_stats` | other sessions' SQL, which can include credentials |
| `pg_monitor` | what `pg_read_all_settings`, `pg_read_all_stats` and `pg_stat_scan_tables` allow, as a member of them |
| `pg_signal_backend` | canceling and ending the sessions of other roles, but not a superuser's |
| `pg_checkpoint` | CHECKPOINT |
| `pg_database_owner` | what is granted to it, for the owner of the current database. It takes no members |
| `pg_execute_server_program`, `pg_create_subscription`, `pg_stat_scan_tables`, `pg_use_reserved_connections` | nothing yet: the features don't exist here |

A role with `pg_read_server_files` or `pg_write_server_files` can read or
overwrite the database's own files, so treat it as a superuser. Row-level
security also applies to `pg_read_all_data` and `pg_write_all_data`. See
[operations](backup.md) for visibility, timeouts and SQLSTATEs.

## Private catalogs

Every role may read the catalogs, but for those that PostgreSQL keeps from
PUBLIC: `pg_authid`, `pg_shadow`, `pg_largeobject`, `pg_statistic`,
`pg_statistic_ext_data`, `pg_user_mapping`, `pg_config`, `pg_file_settings`,
`pg_hba_file_rules`, `pg_ident_file_mappings`, `pg_replication_origin_status`,
the column `subconninfo` of `pg_subscription`, and in `information_schema` the
view `transforms` and the internal `_pg_foreign_data_wrappers`,
`_pg_foreign_servers`, `_pg_foreign_tables`, `_pg_foreign_table_columns` and
`_pg_user_mappings`. The views over them, such as `pg_stats`, `pg_roles` and
`information_schema.foreign_servers`, are open to all and show each role what
it may see.

Rights to read a relation are checked when a statement is planned, PostgreSQL
checks them when it runs: `PREPARE`, and a `WITH` query that nothing reads,
are refused here (42501) where PostgreSQL accepts them.

## Membership and ownership

`CREATE ROLE ... IN ROLE a ROLE b ADMIN c` makes the new role a member of
`a`, and `b` and `c` members of it, `c` with ADMIN. `ALTER GROUP g ADD USER`
and `DROP USER` change the members of `g`.

Membership edges carry independent INHERIT, SET and ADMIN options.
A new edge inherits the member's INHERIT setting unless overridden.
SET ROLE follows SET edges from the session identity. RESET ROLE restores
that identity. SET SESSION AUTHORIZATION checks the original authenticated
identity. A non-superuser cannot impersonate another session user.
The SQL identity functions return the effective or session role.

The creator owns a table, view, materialized view, named type, schema or routine. Indexes follow their table.
The public schema belongs to pg_database_owner. PUBLIC gets USAGE there.
Grant CREATE explicitly when needed. A table owner can transfer ownership
to a role they can assume with CREATE rights in the schema. REASSIGN OWNED
transfers objects. DROP OWNED drops objects and removes grants. DROP ROLE
reports remaining dependencies. Event triggers count among the objects of all
three, and only a superuser can take one over. Catalog OIDs survive role renames.

Grants on tables cover SELECT, INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES,
TRIGGER and MAINTAIN. MAINTAIN permits the commands listed for `pg_maintain`
above on that table. Column grants cover the first three and REFERENCES.
Schema ACLs cover CREATE and USAGE. The database supports CREATE, CONNECT
and TEMP. Functions and procedures default to PUBLIC EXECUTE. Revoke it
before granting to a restricted group. WITH GRANT OPTION permits delegation.
REVOKE can remove only the grant option and can cascade to dependent grants.
A role that may pass on none or only some of the named rights gets a
warning (01007, or 01006 for REVOKE). Without any right to the object it
gets 42501.

`has_*_privilege` functions exist for every kind of object above, and for
languages, tablespaces, parameters, servers and foreign-data wrappers.
`row_security_active` tells whether policies apply to the current role.

The binder checks resolved relation OIDs and column origins, including
wildcards, joins, predicates, subqueries and RETURNING. Table COPY TO uses
the SELECT path. COPY FROM checks its target columns. Extended queries are
analyzed when prepared and rebound for execution. SPI plan keys include
the effective role, schema path and catalog generation. A catalog change
invalidates cached plans. Transactions publish the new committed login
snapshot after commit. Standbys rebuild it at the replay boundary.

## Privileges through views

The caller needs privileges on the view, including the columns read by
predicates and RETURNING. Each ordinary view checks its input relations
as its owner. `WITH (security_invoker=true)` uses the caller even beneath
an owner-checked view. Each scan keeps its input OID and role OID. This
also decides RLS bypass and which policies apply. Expressions such as
current_user and invoker functions still see the caller. New views and
trigger WHEN expressions bind user routines, builtins, types and literal
sequence references at creation. Changing the caller's search_path cannot
redirect a bound call. An unavailable routine fails closed.

Automatic writes map read and written columns at each layer. The base
policies filter old rows and check replacements. CHECK OPTION sees the
result of BEFORE triggers. INSTEAD OF functions run with normal routine
security. Materialized reads use only the snapshot ACL. REFRESH requires
ownership and runs as the owner with a restricted search path.

## Named types and temporary tables

Enums, composites and domains default to PUBLIC USAGE. Use
`REVOKE USAGE ON TYPE mood FROM PUBLIC` before granting access to a
smaller group. USAGE gates new column and routine dependencies. Revoking
it leaves existing values and casts usable. Table defaults include views
and materialized views. Type defaults include domains. ALTER OWNER,
REASSIGN OWNED and DROP OWNED use the same ACL owner OIDs.

TEMP on the database permits creating session-local tables and views.
Their ACLs share their temporary catalog and undo log. SET ROLE does
not change ownership. Other connections cannot see these relations.

## Sequence privileges

Use GRANT and REVOKE ON SEQUENCE or ON ALL SEQUENCES IN SCHEMA.
The effective user needs USAGE or UPDATE for nextval, USAGE or SELECT
for currval and lastval, and UPDATE for setval. A serial default invokes
nextval with caller privileges. An identity column uses an internal
counter and requires only the table privileges for that write. Linked
sequences follow table ownership changes. An older counter without an
ACL inherits the linked table owner or the bootstrap role if standalone.

## Elevated routines

Use SECURITY INVOKER unless a routine must exercise the owner's rights.
Following PostgreSQL's SECURITY DEFINER guidance, set a trusted search_path
on the routine, put pg_temp last and schema-qualify sensitive references.
Exclude schemas where untrusted users can create objects. In one transaction,
create the routine, revoke PUBLIC EXECUTE and grant EXECUTE to intended callers.
For example, with a trusted inventory schema and an existing items table,

```sql
BEGIN;
CREATE FUNCTION inventory.item_count() RETURNS bigint
  LANGUAGE sql SECURITY DEFINER
  SET search_path = pg_catalog, inventory, pg_temp
  AS 'SELECT count(*) FROM inventory.items';
REVOKE EXECUTE ON FUNCTION inventory.item_count() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION inventory.item_count() TO reporting;
COMMIT;
```

rattleDB uses only pg_catalog when an unpinned definer call changes the
effective role. Calls by the function owner keep the existing path.
PostgreSQL may inherit the caller's path. Function settings and identity are scoped to
the call. The trigger creator needs TRIGGER and EXECUTE. A trigger fires
under the invoking identity unless the trigger function is a definer.

`CREATE INDEX`, `REINDEX`, `ANALYZE` (automatic too) and `VACUUM FULL` run the functions in a
table's index and statistics expressions as the table's owner, with
`search_path` set to `pg_catalog, pg_temp`, whoever gives the command. So a
superuser who maintains someone's table never lends them more rights. Such a
function can't change the role (`42501`). An INSERT or UPDATE runs them as the
current user, as PostgreSQL does.

## Row policies

```sql
CREATE TABLE notes(tenant text, body text);
ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
CREATE POLICY own_notes ON notes TO reporting
  USING (tenant = current_user) WITH CHECK (tenant = current_user);
GRANT SELECT, INSERT, UPDATE, DELETE ON notes TO reporting;
```

Ordinary privileges are required first. For the applicable command and roles,
at least one permissive policy and all restrictive policies must pass.
No matching permissive policy means default deny. USING filters old rows.
WITH CHECK tests new rows after BEFORE ROW triggers and falls back to USING.
Superusers and BYPASSRLS roles bypass policies. Owners bypass them unless
FORCE ROW LEVEL SECURITY is set. COPY FROM rejects protected targets.

The policies are tested before the conditions of the query. As in PostgreSQL,
only a condition that is cheaper than the first policy and can't tell anything about
a hidden row, such as `id = 5`, may come before them.

## Security and upgrades

For the bootstrap alias, HBA must select the same allowed method for
`postgres` and `rattledb` at the same address, database and replication mode.
An alias match cannot override a rejection or missing canonical match.
The canonical users-file verifier takes precedence. Without HBA, **both
names allow unrestricted administrator access**.

On primary startup, new users-file names and the configured replication
name receive durable role OIDs. These external identities have no SQL
login by default. Configuration enables the file login or sender while
present. Configured names cannot be dropped, renamed or taken over in SQL.
A SQL-created role colliding with a configured name prevents startup.
Provision external names on the primary before standby use.
Removing configuration leaves the role and its ownership in the catalog.
Review grants, reassign objects and drop unused roles explicitly.

New relations, named types, schemas and routines record owner OIDs in ACLs.
Old named types have no stored creator. Only a superuser may administer
them until an explicit ALTER TYPE or ALTER DOMAIN OWNER TO assigns one.
Indexes follow their table. Upgrade the primary first, then refresh older
standbys from a new backup. At upgrade a legacy owner name resolves once.
An unknown name receives a non-superuser identity with SQL login disabled.
For legacy routines without ACLs, ownership goes to the bootstrap role.
An unrecorded SECURITY DEFINER grant is unsafe to assume, so PUBLIC gets
no EXECUTE on those routines. Explicit ACLs survive. Audit the routine
body and path before granting execution.

Only superusers may grant or revoke superuser roles. Membership grants
are tracked separately per grantor. A revoke by another grantor leaves
the original membership intact.

A missing policy clause contributes no qualification. Without a permissive
qualification the operation is denied, even for an unconditional UPDATE
or DELETE. A write that reads target columns also applies SELECT policies,
including to updated rows. Row-level security suppresses failing-row and
duplicate-key details. Otherwise a failing row can show readable and
written columns. A duplicate key requires read access to every key column.

## Boundaries

- Policy expressions can call user functions and hold subqueries. A
  subquery reads its tables as the querying role, through those tables' own
  policies; a policy that needs itself to read its table fails with 42P17. A policy depends on
  the tables, columns, views and functions it uses and follows their
  renames. `pg_policies` shows the expression as it was written, where
  PostgreSQL prints it anew. MERGE into a table whose INSERT policy needs
  itself reports 42501 instead of 42P17.
  Combined SELECT and write-policy checks cover common predicates and
  RETURNING. Complex write expressions can differ from PostgreSQL.
- Row policies require permanent base tables.
  Cross-session changes to detached temporary ACLs are unsupported.
  DROP ROLE sees only the current session's temporary objects. A temporary
  object that another session created for a dropped role keeps a dangling
  owner and fails closed: only a superuser can use it, and it disappears
  with its session. PostgreSQL refuses the DROP ROLE instead.
- CREATE VIEW does not check USAGE on domains of computed columns
  (`SELECT 1::d`), because the binder resolves a domain cast to its base
  type. This only lets a user pin the domain; it exposes no data.
- Privileges of built-in functions, types and system catalogs can't be
  changed: 0A000 for a function or type, 42501 for a catalog. A function that
  PostgreSQL keeps from PUBLIC, such as `pg_reload_conf`, stays restricted.
- Intricate grant cycles, default privilege lists
  and some ownership dependency diagnostics differ. Catalog records must
  fit the store's row limit. Large ACLs can reach it.
- The information schema does not yet filter all unrelated metadata views
  by visibility. pg_roles and pg_user redact credentials. pg_authid and
  pg_shadow require a superuser or `pg_read_all_data`.
- The proofs check the Rattle program. Authorization and timing properties
  still need independent security review before deployment.

## Tests

The recorded SQL files are `roles.sql`, `objects_roles.sql`, `role_security.sql`,
`role_matrix.sql`, `predefined_roles.sql`, `role_membership_options.sql` and
`grant_options.sql`. `tests/clients/roles.py` compares a dump and restore of
roles with stock clients: it needs disposable clusters, `RATTLEDB_REF_NAME`
(the reference container), `RATTLEDB_PORT` (the source) and
`RATTLEDB_RESTORE_PORT` (the empty target). These tests cover known paths and
do not prove the absence of authorization bugs.
