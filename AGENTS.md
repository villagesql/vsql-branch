# AGENTS.md — vsql_branch

Guidance for AI coding assistants working in this repository.

## What this is

`vsql_branch` is a VillageSQL (VEF) extension written in Rust. It gives database
branching on one local server: a branch is a new database that copies a source
database, with or without its rows. It is built with the
[VillageSQL Rust SDK](https://github.com/villagesql/vsql-rust-sdk).

## Build and test

```bash
export VillageSQL_BUILD_DIR=/path/to/villagesql/build
cargo vsql install          # build + package + install the .veb
cargo vsql test             # run the MTR suite
cargo vsql test --record    # regenerate expected results
```

The server must run with `--vsql_allow_preview_extensions=ON`. Each test sets
it in its `mysql-test/t/<test>-master.opt` file. `branch_features` also needs
`vsql_network_address.veb` and `vsql_vector.veb` in the server's VEB directory,
and skips itself when they are missing.

## Layout

| Path | Role |
|---|---|
| `src/lib.rs` | The SQL functions, the background worker loop, `extension!` registration |
| `src/state.rs` | Shared state under one lock: branches, operations, the work queue, name checks |
| `src/worker.rs` | Everything that runs SQL: the registry table, copy, reset, delete |
| `src/tools.rs` | The MCP tool list that `mcp_tools()` returns |
| `mysql-test/` | MTR suite (`t/`, `r/`) |

## Non-obvious rules

- **A SQL function cannot run SQL.** A `sql_query` session opens only from a
  `thread_worker` callback. The functions in `lib.rs` change shared state and
  queue work; `worker.rs` does the work on the next wakeup.
- **The worker's session skips privilege checks.** `state::check_name` is the
  only guard against SQL injection. Put a caller's text into SQL only after it
  passes that check, and quote every name the server reports with `ident`.
  Registry rows are checked again at load, because a row is caller text too.
- **Never open a SQL session in the Enable callback.** It runs inside the
  server's system-variable lock. Loading the registry waits for the next
  Periodic wakeup (`PENDING_START`).
- **Never import a tablespace for a table with extension storage.** On
  0.0.8-dev a failed import of such a table left a table that crashed the
  server on `DROP`. `copy_rows` sends every table with a custom-type column or
  a custom index through `INSERT ... SELECT`.
- **Do not wrap a function call in a derived table or a CTE in tests.** The
  server sizes that column from the argument width, and the result comes back
  empty. Use a user variable or `JSON_TABLE`.
- Tool names live in `src/tools.rs` only. Change a `name` there when the cloud
  MCP names are fixed; the `handler` names are the SQL functions and stay.

## Conventions

- One conceptual change per PR.
- Bump `manifest.json` and `Cargo.toml` versions together for any behavior
  change. Versions stay on `0.0.x`.
- Any error string or command output in docs must come from a real run.
