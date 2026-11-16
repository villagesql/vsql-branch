# Testing vsql_branch

## Requirements

- A VillageSQL server build, with `VillageSQL_BUILD_DIR` pointing at it.
- Rust 1.87 or later and `cargo-vsql` (`cargo install cargo-vsql`).
- For `branch_features`: `vsql_network_address.veb` and `vsql_vector.veb` in
  the server's VEB directory. The test skips itself when either is missing.

Each test turns on `vsql_allow_preview_extensions` in its own
`mysql-test/t/<test>-master.opt` file.

## Run the suite

```bash
export VillageSQL_BUILD_DIR=/path/to/villagesql/build
cargo vsql test
```

`cargo vsql test` installs the extension and runs every test in
`mysql-test/t/`. MTR stops at the first failing test. To run every test while
one fails, install and call MTR directly:

```bash
cargo vsql install
cd "$VillageSQL_BUILD_DIR/mysql-test"
perl mysql-test-run.pl --suite=/absolute/path/to/vsql-branch/mysql-test --force
```

## Regenerate expected results

After you change a test, record its result and read the diff before you commit:

```bash
cargo vsql test --record
git diff mysql-test/r/
```

## Tests

| Test | What it covers |
|---|---|
| `branch_lifecycle` | Create, list, describe, connection string, reset, and delete in both modes; a branch of a branch; foreign keys, views, and triggers that point at the branch, including a trigger whose body names the source database |
| `branch_refusals` | Every refused input: bad names, names over 64 characters, system databases, an existing database, a missing source, bad JSON, a busy branch; rollback after a copy fails part-way; a reset whose source is gone |
| `branch_features` | Data and schema-only copies of a plain table, an `INET` column, a `FULLTEXT` index, generated columns, an expression default, partitions, a MyISAM table, a table name with a hyphen, and an `SVECTOR` column with an HNSW custom index |
| `branch_mcp_tools` | The MCP tool list: valid JSON, every field present, every handler a function of this extension |

The include files `branch_setup.inc`, `branch_wait.inc`, and
`branch_cleanup.inc` install the extension and start its worker, wait for an
operation to finish, and remove everything at the end.
