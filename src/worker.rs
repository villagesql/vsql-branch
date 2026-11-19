// vsql-branch — database branching for MySQL on a local VillageSQL server.
// Copyright (C) 2026 VillageSQL. Licensed under GPL-2.0.

//! The work that needs SQL: the registry table, and making, resetting and
//! dropping a branch database. Runs on the worker thread only.
//!
//! The worker's session runs with `skip_grants()`, so the server checks no
//! privilege here. Every name put into SQL text is either a name that passed
//! `state::check_name`, or a name the server itself reported, quoted with
//! `ident`. Registry rows are checked again when they are loaded, because any
//! account that can write that table could otherwise put SQL into them.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

use villagesql::preview::sql_query::{QueryResult, Session};

use crate::state::{self, Branch, Job, Mode, ACTIVE, FAILED, REGISTRY_DB, RUNNING};

/// Seconds the worker waits for a table lock. The server default is a year, so
/// one open transaction on a source table would otherwise stop the worker, and
/// every writer queued behind its `FLUSH TABLES ... FOR EXPORT`.
const LOCK_WAIT_TIMEOUT: u32 = 30;

type Rows = Vec<Vec<Option<String>>>;

fn exec<'a>(s: &Session<'a>, sql: &str) -> Result<QueryResult<'a>, String> {
    let r = s
        .execute(sql)
        .ok_or_else(|| format!("could not run statement: {sql}"))?;
    match r.error() {
        Some(e) => Err(format!("ERROR {} ({}): {}", e.errno, e.sqlstate, e.message)),
        None => Ok(r),
    }
}

fn rows(s: &Session, sql: &str) -> Result<Rows, String> {
    let mut r = exec(s, sql)?;
    let n = r.num_columns();
    let mut out = Vec::new();
    while let Some(row) = r.next_row() {
        out.push((0..n).map(|i| row.get_str(i).map(str::to_owned)).collect());
    }
    Ok(out)
}

/// The first column of every row.
fn column(s: &Session, sql: &str) -> Result<Vec<String>, String> {
    Ok(rows(s, sql)?
        .into_iter()
        .filter_map(|r| r.into_iter().next().flatten())
        .collect())
}

/// The first column of the first row.
fn value(s: &Session, sql: &str) -> Result<String, String> {
    column(s, sql)?
        .into_iter()
        .next()
        .ok_or_else(|| format!("no result from {sql}"))
}

/// The one row of a `SHOW CREATE` statement.
fn show_row(s: &Session, sql: &str) -> Result<Vec<Option<String>>, String> {
    rows(s, sql)?
        .into_iter()
        .next()
        .ok_or_else(|| format!("no result from {sql}"))
}

/// Column `i` of the row of a `SHOW CREATE` statement.
fn show_create(s: &Session, sql: &str, i: usize) -> Result<String, String> {
    show_row(s, sql)?
        .get_mut(i)
        .and_then(Option::take)
        .ok_or_else(|| format!("no result from {sql}"))
}

/// Runs a view or trigger definition with the session settings it was created
/// with, which the server stores with it, so the copy keeps its character set,
/// collation and (for a trigger) SQL mode. `build` sets them back afterwards.
fn exec_with(
    s: &Session,
    ddl: &str,
    row: &[Option<String>],
    settings: &[(&str, usize)],
) -> Result<(), String> {
    for (var, i) in settings {
        // The values are names and comma-separated lists of names.
        if let Some(v) = row.get(*i).and_then(Option::as_deref).filter(|v| {
            v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b',')
        }) {
            exec(s, &format!("SET SESSION {var} = '{v}'"))?;
        }
    }
    exec(s, ddl).map(drop)
}

/// Quotes an identifier with backticks.
fn ident(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

fn drop_db(s: &Session, db: &str) -> Result<(), String> {
    exec(s, &format!("DROP DATABASE IF EXISTS {}", ident(db))).map(drop)
}

fn alter(s: &Session, db: &str, t: &str, action: &str) -> Result<(), String> {
    exec(
        s,
        &format!("ALTER TABLE {}.{} {action}", ident(db), ident(t)),
    )
    .map(drop)
    .map_err(|e| format!("table {t}: {e}"))
}

/// Changes every qualifier that names database `src` in a view or trigger
/// definition to `dst`, so the copy reads and writes the branch, not the
/// source. The server writes a view's qualifiers in backquotes, but keeps a
/// trigger's statement as its author typed it, so a bare `src.` at the start of
/// a word changes too. A string literal that contains the same text changes as
/// well.
fn retarget(ddl: &str, src: &str, dst: &str) -> String {
    let quoted = ddl.replace(&format!("{}.", ident(src)), &format!("{}.", ident(dst)));
    let pattern = format!("{src}.");
    let bytes = quoted.as_bytes();
    let mut out = String::with_capacity(quoted.len());
    let mut last = 0;
    for (i, _) in quoted.match_indices(&pattern) {
        let inside_word = i
            .checked_sub(1)
            .is_some_and(|j| bytes[j].is_ascii_alphanumeric() || b"_$`.".contains(&bytes[j]));
        if !inside_word {
            out.push_str(&quoted[last..i]);
            out.push_str(dst);
            out.push('.');
            last = i + pattern.len();
        }
    }
    out.push_str(&quoted[last..]);
    out
}

/// Sets up a worker session before it runs anything.
pub fn configure(s: &Session) -> Result<(), String> {
    exec(
        s,
        &format!("SET SESSION lock_wait_timeout = {LOCK_WAIT_TIMEOUT}"),
    )
    .map(drop)
}

/// Creates the registry table and loads it. Returns the server port and the
/// branches. Runs once, on the first wakeup after the worker is switched on.
pub fn init(s: &Session) -> Result<(u32, BTreeMap<String, Branch>), String> {
    let db = ident(REGISTRY_DB);
    exec(s, &format!("CREATE DATABASE IF NOT EXISTS {db}"))?;
    exec(
        s,
        &format!(
            "CREATE TABLE IF NOT EXISTS {db}.branches (\
               name VARCHAR(64) NOT NULL PRIMARY KEY,\
               src_branch_id VARCHAR(64) NOT NULL,\
               mode VARCHAR(16) NOT NULL,\
               status VARCHAR(16) NOT NULL,\
               created_at VARCHAR(32) NOT NULL,\
               updated_at VARCHAR(32) NOT NULL) ENGINE=InnoDB"
        ),
    )?;
    // A branch that was mid-operation when the server stopped is in an unknown
    // state. Mark it failed; a reset or a delete recovers it.
    exec(
        s,
        &format!("UPDATE {db}.branches SET status='{FAILED}' WHERE status<>'{ACTIVE}'"),
    )?;
    let port = value(s, "SELECT @@port")?
        .parse()
        .map_err(|e| format!("could not read @@port: {e}"))?;
    let mut branches = BTreeMap::new();
    for r in rows(
        s,
        &format!(
            "SELECT name, src_branch_id, mode, status, created_at, updated_at FROM {db}.branches"
        ),
    )? {
        let [name, src, mode, status, created_at, updated_at] = <[Option<String>; 6]>::try_from(r)
            .map_err(|_| "registry query returned the wrong columns".to_owned())?
            .map(Option::unwrap_or_default);
        let checked = state::check_name("name", &name)
            .and(state::check_name("src_branch_id", &src))
            .and(Mode::parse(&mode).ok_or_else(|| format!("unknown mode '{mode}'")))
            .and_then(|mode| {
                if state::is_time(&created_at) && state::is_time(&updated_at) {
                    Ok(mode)
                } else {
                    Err(format!("bad time '{created_at}' or '{updated_at}'"))
                }
            });
        match checked {
            Ok(mode) => {
                let status = if status == ACTIVE { ACTIVE } else { FAILED };
                branches.insert(
                    name.clone(),
                    Branch {
                        name,
                        src,
                        mode,
                        status,
                        created_at,
                        updated_at,
                    },
                );
            }
            Err(e) => eprintln!("vsql_branch: registry row '{name}' is not loaded: {e}"),
        }
    }
    Ok((port, branches))
}

/// Runs one queued operation and records its result in the registry and in the
/// shared state.
pub fn run(s: &Session, op_id: &str) {
    let Some((job, mut branch)) = state::with(|st| {
        let op = st.ops.get_mut(op_id)?;
        let Some(b) = st.branches.get(&op.branch).cloned() else {
            op.finish(Err(format!("branch '{}' no longer exists", op.branch)));
            return None;
        };
        op.state = RUNNING;
        op.updated_at = state::now();
        Some((op.job, b))
    }) else {
        return;
    };

    // The registry records the in-progress status first, so a server stop
    // part-way leaves a row that the next start marks failed.
    let result = save(s, &branch).and_then(|()| match job {
        Job::Create => build(s, &branch),
        // Check the source before the branch is dropped, so that a reset from a
        // source that is gone leaves the branch as it was.
        Job::Reset => charset(s, &branch.src).and_then(|_| {
            drop_db(s, &branch.name)?;
            build(s, &branch)
        }),
        Job::Delete => drop_db(s, &branch.name),
    });

    // A failed create leaves no branch, and a delete removes it. After a failed
    // reset or delete, the branch is active if its database is still there, and
    // failed if it is gone.
    let status = match (job, &result) {
        (Job::Delete, Ok(())) | (Job::Create, Err(_)) => None,
        (_, Ok(())) => Some(ACTIVE),
        (_, Err(_)) if charset(s, &branch.name).is_ok() => Some(ACTIVE),
        (_, Err(_)) => Some(FAILED),
    };
    branch.updated_at = state::now();
    let saved = match status {
        None => exec(
            s,
            &format!(
                "DELETE FROM {}.branches WHERE name='{}'",
                ident(REGISTRY_DB),
                branch.name
            ),
        )
        .map(drop),
        Some(status) => {
            branch.status = status;
            save(s, &branch)
        }
    };
    // When the registry write fails, the row still holds the in-progress status,
    // which the next start reads as failed. Memory says failed now to match.
    let status = if saved.is_err() { Some(FAILED) } else { status };

    state::with(|st| {
        match status {
            None => {
                st.branches.remove(&branch.name);
            }
            Some(status) => {
                if let Some(b) = st.branches.get_mut(&branch.name) {
                    b.status = status;
                    b.updated_at.clone_from(&branch.updated_at);
                }
            }
        }
        if let Some(op) = st.ops.get_mut(op_id) {
            op.finish(result.and(saved));
        }
    });
}

/// Writes the branch's row to the registry.
fn save(s: &Session, b: &Branch) -> Result<(), String> {
    exec(
        s,
        &format!(
            "REPLACE INTO {}.branches VALUES ('{}','{}','{}','{}','{}','{}')",
            ident(REGISTRY_DB),
            b.name,
            b.src,
            b.mode.as_str(),
            b.status,
            b.created_at,
            b.updated_at
        ),
    )
    .map(drop)
}

/// The default character set and collation of database `db`, or an error when
/// it does not exist.
fn charset(s: &Session, db: &str) -> Result<(String, String), String> {
    let r = rows(
        s,
        &format!(
            "SELECT DEFAULT_CHARACTER_SET_NAME, DEFAULT_COLLATION_NAME \
             FROM information_schema.SCHEMATA WHERE SCHEMA_NAME='{db}'"
        ),
    )?;
    match r.into_iter().next().as_deref() {
        Some([Some(cs), Some(co)]) => Ok((cs.clone(), co.clone())),
        _ => Err(format!("database '{db}' does not exist")),
    }
}

/// What a failed copy has to undo.
#[derive(Default)]
struct Undo {
    created: bool,
    /// The branch's directory, once a data copy starts putting files into it.
    dir: Option<PathBuf>,
    copied: Vec<PathBuf>,
}

/// Makes database `b.name` a copy of `b.src`. On any failure it unlocks the
/// source tables, drops the new database, and deletes the files it copied, so
/// that a later create of the same name does not fail on a leftover directory.
fn build(s: &Session, b: &Branch) -> Result<(), String> {
    let mut undo = Undo::default();
    let result = copy(s, b, &mut undo);
    if result.is_err() {
        let _ = exec(s, "UNLOCK TABLES");
        if undo.created {
            let _ = drop_db(s, &b.name);
        }
        for f in &undo.copied {
            let _ = fs::remove_file(f);
        }
        if let Some(dir) = &undo.dir {
            let _ = fs::remove_dir(dir);
        }
    }
    let _ = exec(
        s,
        "SET SESSION foreign_key_checks = 1, sql_mode = DEFAULT, \
         character_set_client = DEFAULT, collation_connection = DEFAULT",
    );
    result
}

fn copy(s: &Session, b: &Branch, undo: &mut Undo) -> Result<(), String> {
    let (src, dst) = (b.src.as_str(), b.name.as_str());
    let (cs, collation) = charset(s, src)?;
    let tables = column(
        s,
        &format!(
            "SELECT TABLE_NAME FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA='{src}' AND TABLE_TYPE='BASE TABLE' ORDER BY TABLE_NAME"
        ),
    )?;

    exec(
        s,
        &format!(
            "CREATE DATABASE {} CHARACTER SET {} COLLATE {}",
            ident(dst),
            ident(&cs),
            ident(&collation)
        ),
    )?;
    undo.created = true;

    // Tables are created in name order, so a foreign key can name a table that
    // does not exist yet. `SHOW CREATE TABLE` leaves a table in the same
    // database unqualified, so `USE` points those references at the branch.
    exec(s, "SET foreign_key_checks=0")?;
    exec(s, &format!("USE {}", ident(dst)))?;
    let mut ddls = HashMap::new();
    for t in &tables {
        let ddl = show_create(
            s,
            &format!("SHOW CREATE TABLE {}.{}", ident(src), ident(t)),
            1,
        )?;
        exec(s, &ddl).map_err(|e| format!("table {t}: {e}"))?;
        ddls.insert(t.as_str(), ddl);
    }

    if b.mode == Mode::Data {
        copy_rows(s, &ddls, src, dst, undo)?;
    }

    copy_views(s, src, dst)?;

    // A trigger's original statement names its own table unqualified when the
    // author wrote it that way, so `USE` makes it a trigger on the branch table.
    for name in column(
        s,
        &format!(
            "SELECT TRIGGER_NAME FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA='{src}' \
             ORDER BY EVENT_OBJECT_TABLE, ACTION_TIMING, EVENT_MANIPULATION, ACTION_ORDER"
        ),
    )? {
        // Columns: Trigger, sql_mode, SQL Original Statement,
        // character_set_client, collation_connection, Database Collation.
        let row = show_row(
            s,
            &format!("SHOW CREATE TRIGGER {}.{}", ident(src), ident(&name)),
        )?;
        let ddl = row.get(2).cloned().flatten().unwrap_or_default();
        exec_with(
            s,
            &retarget(&ddl, src, dst),
            &row,
            &[
                ("sql_mode", 1),
                ("character_set_client", 3),
                ("collation_connection", 4),
            ],
        )
        .map_err(|e| format!("trigger {name}: {e}"))?;
    }
    Ok(())
}

/// Copies the rows of every table. A plain InnoDB table moves as its tablespace
/// file, the fast route. Every other table is copied with `INSERT ... SELECT`:
/// a tablespace import cannot move an engine other than InnoDB, a partitioned
/// table, an encrypted table, a FULLTEXT index, a custom index, or a custom
/// type that keeps data outside the row. No SQL view says which custom types do
/// that, so every custom-type column takes the row route. A failed import of
/// such a table left a table that crashed the server on `DROP` (0.0.8-dev,
/// 2026-11-16).
fn copy_rows(
    s: &Session,
    ddls: &HashMap<&str, String>,
    src: &str,
    dst: &str,
    undo: &mut Undo,
) -> Result<(), String> {
    let datadir = PathBuf::from(value(s, "SELECT @@datadir")?);
    let (src_dir, dst_dir) = (datadir.join(src), datadir.join(dst));
    let row_route: HashSet<String> = column(
        s,
        &format!(
            "SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA='{src}' \
               AND (ENGINE<>'InnoDB' OR CREATE_OPTIONS LIKE '%partitioned%' \
                    OR CREATE_OPTIONS LIKE '%ENCRYPTION%') \
             UNION SELECT TABLE_NAME FROM information_schema.COLUMNS \
               WHERE TABLE_SCHEMA='{src}' AND DATA_TYPE LIKE '%.%' \
             UNION SELECT TABLE_NAME FROM information_schema.STATISTICS \
               WHERE TABLE_SCHEMA='{src}' AND INDEX_TYPE<>'BTREE'"
        ),
    )?
    .into_iter()
    .collect();
    // A name outside [A-Za-z0-9_] is stored under an encoded file name, and a
    // table in a shared or general tablespace has no file of its own.
    let mut tables: Vec<&str> = ddls.keys().copied().collect();
    tables.sort_unstable();
    let (files, inserts): (Vec<&str>, Vec<&str>) = tables.into_iter().partition(|t| {
        !row_route.contains(*t) && state::is_plain(t) && src_dir.join(format!("{t}.ibd")).is_file()
    });

    if !files.is_empty() {
        undo.dir = Some(dst_dir.clone());
        for t in &files {
            alter(s, dst, t, "DISCARD TABLESPACE")?;
        }
        let list: Vec<String> = files
            .iter()
            .map(|t| format!("{}.{}", ident(src), ident(t)))
            .collect();
        // The source tables take no writes until UNLOCK TABLES.
        exec(s, &format!("FLUSH TABLES {} FOR EXPORT", list.join(", ")))?;
        // A table changed between the checks above and the lock would import
        // into a definition that no longer matches its file.
        for t in &files {
            let now = show_create(
                s,
                &format!("SHOW CREATE TABLE {}.{}", ident(src), ident(t)),
                1,
            )?;
            if now != ddls[t] {
                return Err(format!("table {t}: it changed during the copy; try again"));
            }
        }
        for t in &files {
            for ext in ["ibd", "cfg"] {
                let file = format!("{t}.{ext}");
                let (from, to) = (src_dir.join(&file), dst_dir.join(&file));
                undo.copied.push(to.clone());
                fs::copy(&from, &to).map_err(|e| format!("copy {}: {e}", from.display()))?;
            }
        }
        exec(s, "UNLOCK TABLES")?;
        for t in &files {
            alter(s, dst, t, "IMPORT TABLESPACE")?;
            let _ = fs::remove_file(dst_dir.join(format!("{t}.cfg")));
        }
    }

    if !inserts.is_empty() {
        // Generated columns take no values; the server computes them. A column
        // with an expression default is marked DEFAULT_GENERATED and is copied.
        let mut columns: HashMap<String, Vec<String>> = HashMap::new();
        for r in rows(
            s,
            &format!(
                "SELECT TABLE_NAME, COLUMN_NAME FROM information_schema.COLUMNS \
                 WHERE TABLE_SCHEMA='{src}' AND EXTRA NOT LIKE '%VIRTUAL GENERATED%' \
                   AND EXTRA NOT LIKE '%STORED GENERATED%' \
                 ORDER BY TABLE_NAME, ORDINAL_POSITION"
            ),
        )? {
            if let [Some(t), Some(c)] = r.as_slice() {
                columns.entry(t.clone()).or_default().push(ident(c));
            }
        }
        for t in inserts {
            let cols = columns.get(t).map(|c| c.join(", ")).unwrap_or_default();
            exec(
                s,
                &format!(
                    "INSERT INTO {}.{} ({cols}) SELECT {cols} FROM {}.{}",
                    ident(dst),
                    ident(t),
                    ident(src),
                    ident(t)
                ),
            )
            .map_err(|e| format!("table {t}: {e}"))?;
        }
    }
    Ok(())
}

/// Creates the views. The server stores a view's query with every table
/// qualified by its database, so `retarget` points them at the branch. A view
/// that reads another view fails until that view exists, so the loop repeats
/// while each pass creates at least one view.
fn copy_views(s: &Session, src: &str, dst: &str) -> Result<(), String> {
    let mut pending = Vec::new();
    for name in column(
        s,
        &format!("SELECT TABLE_NAME FROM information_schema.VIEWS WHERE TABLE_SCHEMA='{src}'"),
    )? {
        // Columns: View, Create View, character_set_client, collation_connection.
        let row = show_row(
            s,
            &format!("SHOW CREATE VIEW {}.{}", ident(src), ident(&name)),
        )?;
        let ddl = row.get(1).cloned().flatten().unwrap_or_default();
        pending.push((name, retarget(&ddl, src, dst), row));
    }
    while !pending.is_empty() {
        let before = pending.len();
        let mut last = String::new();
        pending.retain(|(name, ddl, row)| {
            let settings = [("character_set_client", 2), ("collation_connection", 3)];
            match exec_with(s, ddl, row, &settings) {
                Ok(_) => false,
                Err(e) => {
                    last = format!("view {name}: {e}");
                    true
                }
            }
        });
        if pending.len() == before {
            return Err(last);
        }
    }
    Ok(())
}
