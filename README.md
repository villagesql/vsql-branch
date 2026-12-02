# VillageSQL Database Branching Extension

`vsql_branch` adds database branching to MySQL. It makes a named copy of a
database on the same server, so you can run a migration or a test suite
against the copy, reset it, and throw it away. It runs inside
[VillageSQL](https://villagesql.com), a drop-in replacement for MySQL with
extensions, and it does not need a second server or any other service.

Branches in the vsql_branch extension work differently from how branches in the VillageSQL managed database service will work when it launches. A vsql_branch branch is one database on
your own server, and you reach it through the same connection. A VillageSQL
managed database service branch will be a separate server that copies every database of its source, and
it has its own connection endpoint.

It uses two preview capabilities of the
VillageSQL extension framework, and it was tested on
`8.4.11-villagesql-0.0.8-dev`. Read [Known limitations](#known-limitations)
before you rely on it.

## What a branch is

A branch is a new database that copies one source database. A branch is
created in one of two modes:

| Mode | What the branch gets |
|---|---|
| `schema-only` (the default) | Every table, view, and trigger, with no rows. |
| `data` | The same definitions, plus every row. |

The branch is an ordinary database, so any MySQL client or driver can connect
to it. Foreign keys, views, and triggers in the branch point at the branch's
own tables. A table `vsql_branches.branches` records each
branch, its source, its mode, and its status.

A SQL function cannot run DDL, so `create_branch`, `reset_branch`, and
`delete_branch` queue the work and return an operation ID at once. A
background worker does the work. Call `get_operation` until its `state` is
`succeeded` or `failed`.

## Quick start

```sql
SET PERSIST vsql_allow_preview_extensions = ON;
INSTALL EXTENSION vsql_branch;
SET PERSIST vsql_branch.worker_enabled = ON;

-- Copy the database `shop`, rows included, into a new database `shop_test`.
SET @r = vsql_branch.create_branch('{"name":"shop_test","src_branch_id":"shop","mode":"data"}');
SELECT JSON_VALUE(@r, '$.operation_id');
```

```
op_1a1e57761460000
```

```sql
SELECT vsql_branch.get_operation('{"operation_id":"op_1a1e57761460000"}');
```

```json
{"branch_id":"shop_test","created_at":"2026-11-16T17:46:08Z","failure_message":null,"id":"op_1a1e57761460000","state":"succeeded","type":"branch_create","updated_at":"2026-11-16T17:46:08Z"}
```

Then point your tests at the branch:

```sql
SELECT vsql_branch.get_connection_string('{"branch_id":"shop_test","user":"app"}');
-- {"connection_string":"mysql://app@127.0.0.1:3337/shop_test"}  (this server listens on port 3337)
```

To undo every change on the branch, reset it. To remove it, delete it. Each
call returns an operation; wait for it to succeed before the next call on the
same branch, because a branch takes one operation at a time.

```sql
SELECT vsql_branch.reset_branch('{"branch_id":"shop_test"}');
SELECT vsql_branch.delete_branch('{"branch_id":"shop_test"}');
```

## Building

Requires the [VillageSQL Rust SDK](https://github.com/villagesql/vsql-rust-sdk)
and `cargo-vsql` (`cargo install cargo-vsql`).

```bash
export VillageSQL_BUILD_DIR=/path/to/villagesql/build
cargo vsql install
```

`cargo vsql install` builds the extension, packages `vsql_branch.veb`, and
copies it into the server's VEB directory.

## Installing

The extension needs `vsql_allow_preview_extensions=ON`, because the two
capabilities it uses are preview capabilities. Set it before the install:

```sql
SET PERSIST vsql_allow_preview_extensions = ON;
INSTALL EXTENSION vsql_branch;
SET PERSIST vsql_branch.worker_enabled = ON;
```

`vsql_branch.worker_enabled` starts the background worker that makes, resets,
and drops branches. Until the worker runs, every function except `mcp_tools`
fails. From the `mysql` client:

```
ERROR 3200 (HY000) at line 1: VDF error in function 'list_branches': vsql_branch: the vsql_branch worker is not running. Run SET PERSIST vsql_branch.worker_enabled = ON
```

`UNINSTALL EXTENSION vsql_branch` removes the persisted
`vsql_branch.worker_enabled` value, so run the `SET PERSIST` again after a
reinstall.

## Function reference

Every function takes one JSON string and returns a JSON string. SQL `NULL`
counts as `{}`. A bad argument fails the statement with `ERROR 3200` and a
message that starts with `vsql_branch:`.

| Function | Arguments | Returns |
|---|---|---|
| `create_branch` | `name`, `src_branch_id`, `mode` (optional) | `{"branch": {...}, "operation_id": "..."}` |
| `list_branches` | none | `{"items": [branch, ...]}` |
| `describe_branch` | `branch_id` | one branch |
| `reset_branch` | `branch_id` | an operation |
| `delete_branch` | `branch_id` | an operation |
| `get_connection_string` | `branch_id`, `user` (optional) | `{"connection_string": "mysql://..."}` |
| `get_operation` | `operation_id` | an operation |
| `mcp_tools` | (no argument) | the MCP tool list, see [Using it from an AI agent](#using-it-from-an-ai-agent) |

- `name` is the branch name, and also the name of the new database. It must be
  1 to 64 characters from A-Z, a-z, 0-9, and `_`, and must not match an
  existing database.
- `src_branch_id` names the source database. It can be any database except
  `mysql`, `sys`, `information_schema`, `performance_schema`, `villagesql`, and
  `vsql_branches`, and it can be another branch.
- `branch_id` is the branch name.

A branch looks like this:

```json
{"created_at":"2026-11-16T17:46:08Z","database":"shop_test","id":"shop_test","mode":"data","name":"shop_test","src_branch_id":"shop","status":"active","updated_at":"2026-11-16T17:46:08Z"}
```

`status` is `pending` while the branch is made or reset, `active` when it is
ready, `deleting` while it is dropped, and `failed` when a reset failed after
the old copy was dropped. Reset or delete a failed branch to recover it.

An operation has `id`, `type` (`branch_create`, `branch_reset`, or
`branch_delete`), `branch_id`, `state` (`pending`, `running`, `succeeded`, or
`failed`), `failure_message`, `created_at`, and `updated_at`.

Read a result with a user variable, `JSON_VALUE`, or `JSON_TABLE`. Do not put a
call in a derived table or a common table expression: the server sizes that
column from the argument, and the result comes back empty.

```sql
SELECT name, status FROM JSON_TABLE(vsql_branch.list_branches(NULL), '$.items[*]'
  COLUMNS (name VARCHAR(64) PATH '$.name', status VARCHAR(16) PATH '$.status')) AS b;
```

## How a branch is copied

The worker copies each table definition with `SHOW CREATE TABLE`, so foreign
keys, generated columns, `FULLTEXT` indexes, partitions, custom-type columns,
and custom indexes come across. It copies views and triggers the same way, and
changes any name of the source database inside them to the branch, so a view
reads the branch and a trigger writes to the branch. Views keep their character
set and collation. Triggers also keep their SQL mode.

In `data` mode, a plain InnoDB table moves as its tablespace file, which is
fast: the worker runs `FLUSH TABLES ... FOR EXPORT`, copies the `.ibd` and
`.cfg` files, runs `UNLOCK TABLES`, and imports them into the branch. Every
other table is copied row by row with `INSERT ... SELECT`. That includes any
table with a `FULLTEXT` index, a custom index, or a custom-type column, because
a tablespace import does not carry the storage those keep outside the table.

On a MacBook with `8.4.11-villagesql-0.0.8-dev`, a data branch of a database
that held one 576 MB table (500,000 rows) took 1.0 seconds as a plain InnoDB
table. With an added `INET` column, which sends the table through
`INSERT ... SELECT`, the same rows took 2.8 seconds. Both times are wall-clock
times that include polling `get_operation` every 0.1 seconds.

A failed copy is rolled back: the worker unlocks the source tables, drops the
branch database, and deletes any files it copied.

## Using it from an AI agent

`mcp_tools()` returns the branch functions as Model Context Protocol tools:
for each tool, a `name`, a `description`, an `inputSchema`, the `handler`
function that runs it, and a `kind` (`read` or `write`). The tool names are
`create_branch`, `list_branches`, `describe_branch`, `reset_branch`,
`delete_branch`, `get_connection_string`, and `get_operation`.

[`vsql-mcp`](https://github.com/villagesql/vsql-mcp) 0.0.10 and later reads
this list and offers each tool to the agent as `vsql_branch__<name>`, such as
`vsql_branch__create_branch`. It offers the three `write` tools
(`create_branch`, `reset_branch`, and `delete_branch`) only while
`vsql_mcp.allow_write` is `ON`.

An agent then works on a branch with the other `vsql-mcp` tools. It runs a
migration on the branch with the `ddl` tool, which needs
`vsql_mcp.allow_ddl = ON`, and it writes test rows with the `write` tool:

```sql
SET GLOBAL vsql_mcp.allow_write = ON;
SET GLOBAL vsql_mcp.allow_ddl = ON;
```

## Known limitations

- **A data branch is a full copy.** Its time and disk use grow with the data.
  A plain InnoDB table is copied file by file, which is fast; every other table
  is copied row by row, which is slower.
- **Source tables do not take writes while their files are copied.** Between
  `FLUSH TABLES ... FOR EXPORT` and `UNLOCK TABLES`, writes to those tables
  wait. The worker waits at most 30 seconds for a lock, then fails the
  operation.
- **Tables in a data branch can come from different moments.** Tables copied
  as files are read at the moment of the lock; tables copied row by row are
  read after it, each at its own moment. Branch an idle source if the tables must agree.
- **A branch is a database on the same server.** It shares the server's
  memory, disk, and accounts.
- **Stored procedures, functions, and events are not copied.** Tables, views,
  and triggers are.
- **A view whose table is gone fails the copy**, because the branch cannot
  create it.
- **Names in strings can change.** Inside view and trigger definitions, the
  worker changes the source database name followed by a dot, with or without
  backquotes, to the branch name. It also changes that text inside a string
  literal.
- **Preview capabilities.** The extension needs
  `vsql_allow_preview_extensions=ON`, because it uses `thread_worker` and
  `sql_query`, which can change between releases.
- **A branch does not expire**, cannot start from an earlier point in time,
  and does not merge back to its source.
- **Operations live in memory.** A restart forgets them, and a branch that was
  mid-operation comes back as `failed`.

## Security considerations

The worker runs its SQL without checking the caller's privileges, so the
extension is the only guard on what it runs.

- Every account can call the functions, including an account that has only
  `USAGE` (tested). Such an account can copy any database that is not a system
  database, and reset or drop any branch. Whether it can then read the branch
  depends on its own grants. Install the extension only on a server whose
  accounts you trust with that.
- The extension puts a database name into SQL only after it passes the
  A-Z, a-z, 0-9, and `_` check, and it quotes every table, view, and trigger
  name that the server reports. Rows in `vsql_branches.branches` pass the same
  check when the worker loads them.
- `delete_branch` and `reset_branch` drop only a database that the registry
  table `vsql_branches.branches` records as a branch. So an account that can
  write that table can make the worker drop any database that is not a system
  database. Grant write access to it only to accounts you trust with that.

## Testing

See [TESTING.md](TESTING.md).

## Contributing

See the [VillageSQL Contributing Guide](https://github.com/villagesql/villagesql-server/blob/main/CONTRIBUTING.md).

<!-- Before publishing: the GitHub repository villagesql/vsql-branch does not exist yet. The issue link below assumes that name. -->

## Reporting bugs and requesting features

Open an issue on [GitHub Issues](https://github.com/villagesql/vsql-branch/issues).

## Contact

Join the [VillageSQL Discord](https://discord.gg/KSr6whd3Fr), or open a GitHub
issue.

## License

GPL-2.0. See [LICENSE](LICENSE).
