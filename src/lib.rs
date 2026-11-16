// vsql-branch — database branching for MySQL on a local VillageSQL server.
// Copyright (C) 2026 VillageSQL. Licensed under GPL-2.0.

//! Entry point: the SQL functions, the background worker, and registration.
//!
//! A SQL function cannot run DDL: a `sql_query` session opens only on the
//! worker thread. So `create_branch`, `reset_branch` and `delete_branch` check
//! their input, queue the work, and return an operation at once. The worker
//! does the work on its next wakeup, and `get_operation` reports the result.

mod state;
mod tools;
mod worker;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::LazyLock;
use std::time::Duration;

use serde_json::{json, Map, Value};
use villagesql::preview::sql_query::SqlQueryCapability;
use villagesql::preview::thread_worker::{
    NextWakeup, ThreadHandle, ThreadWorkerCapability, WakeupReason,
};
use villagesql::{InValue, VdfReturn};

use state::{Branch, Job, Mode, State, ACTIVE, FAILED};

/// How often the worker checks the queue.
const TICK: Duration = Duration::from_millis(100);

/// How long the worker waits before it tries again to load the registry.
const RETRY: Duration = Duration::from_secs(5);

/// Set on the Enable wakeup and consumed on the next Periodic wakeup. The
/// Enable callback runs inside the server's system-variable lock, so it opens
/// no SQL session.
static PENDING_START: AtomicBool = AtomicBool::new(false);

fn work(reason: WakeupReason, handle: &ThreadHandle) -> NextWakeup {
    match reason {
        WakeupReason::Enable => PENDING_START.store(true, Ordering::Relaxed),
        WakeupReason::Disable => {
            PENDING_START.store(false, Ordering::Relaxed);
            // The registry is loaded again on the next Enable, so queued work
            // would run against branches that may no longer match it.
            state::with(|st| {
                st.ready = false;
                for id in std::mem::take(&mut st.queue) {
                    if let Some(op) = st.ops.get_mut(&id) {
                        op.finish(Err(
                            "the worker stopped before this operation ran".to_owned()
                        ));
                    }
                }
            });
        }
        WakeupReason::Periodic | WakeupReason::PollFd => {
            let starting = PENDING_START.load(Ordering::Relaxed);
            if !starting && state::with(|st| st.queue.is_empty()) {
                return NextWakeup::unchanged();
            }
            let Some(session) = SQL_QUERY.open(handle) else {
                eprintln!("vsql_branch: could not open a SQL session");
                return NextWakeup::after(RETRY);
            };
            if let Err(e) = worker::configure(&session) {
                eprintln!("vsql_branch: could not configure the SQL session: {e}");
                return NextWakeup::after(RETRY);
            }
            if PENDING_START.swap(false, Ordering::Relaxed) {
                match worker::init(&session) {
                    Ok((port, branches)) => state::with(|st| {
                        st.port = port;
                        st.branches = branches;
                        st.ready = true;
                    }),
                    Err(e) => {
                        eprintln!("vsql_branch: could not load the branch registry: {e}");
                        PENDING_START.store(true, Ordering::Relaxed);
                        return NextWakeup::after(RETRY);
                    }
                }
            }
            while let Some(op) = state::with(|st| st.queue.pop_front()) {
                worker::run(&session, &op);
            }
            return NextWakeup::after(TICK);
        }
    }
    NextWakeup::unchanged()
}

/// The control variable is `vsql_branch.worker_enabled`.
static WORKER: ThreadWorkerCapability = ThreadWorkerCapability::new(work, "worker", TICK, None);

static SQL_QUERY: SqlQueryCapability = SqlQueryCapability::new();

type Args = Map<String, Value>;

/// Parses the one JSON argument. SQL NULL counts as `{}`.
fn parse(args: &[InValue]) -> Result<Args, String> {
    match args.first() {
        Some(InValue::Null) | None => Ok(Map::new()),
        Some(InValue::String(s)) => match serde_json::from_str(s) {
            Ok(Value::Object(m)) => Ok(m),
            _ => Err("the argument must be a JSON object".to_owned()),
        },
        Some(_) => Err("the argument must be a JSON string".to_owned()),
    }
}

fn field<'a>(a: &'a Args, key: &str) -> Result<&'a str, String> {
    a.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{key} is required and must be a string"))
}

fn opt_field<'a>(a: &'a Args, key: &str) -> Result<Option<&'a str>, String> {
    match a.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .map(Some)
            .ok_or_else(|| format!("{key} must be a string")),
    }
}

/// Runs `f` on the shared state, or refuses when the worker is not running.
fn ready<R>(f: impl FnOnce(&mut State) -> Result<R, String>) -> Result<R, String> {
    state::with(|st| {
        if !st.ready {
            return Err("the vsql_branch worker is not running. \
                Run SET PERSIST vsql_branch.worker_enabled = ON"
                .to_owned());
        }
        f(st)
    })
}

/// The branch that `branch_id` names, in any letter case, as `State::find` matches.
fn branch<'a>(st: &'a mut State, a: &Args) -> Result<&'a mut Branch, String> {
    let id = field(a, "branch_id")?;
    st.branches
        .values_mut()
        .find(|b| b.name.eq_ignore_ascii_case(id))
        .ok_or_else(|| format!("branch '{id}' does not exist"))
}

fn reply(args: &[InValue], f: fn(&Args) -> Result<Value, String>) -> VdfReturn {
    match parse(args).and_then(|a| f(&a)) {
        Ok(v) => VdfReturn::string(v.to_string()),
        Err(e) => VdfReturn::error(format!("vsql_branch: {e}")),
    }
}

fn create(a: &Args) -> Result<Value, String> {
    let name = field(a, "name")?;
    let src = field(a, "src_branch_id")?;
    let mode = opt_field(a, "mode")?.map_or(Ok(Mode::SchemaOnly), |m| {
        Mode::parse(m).ok_or("mode must be schema-only or data")
    })?;
    state::check_name("name", name)?;
    state::check_name("src_branch_id", src)?;
    if name.eq_ignore_ascii_case(src) {
        return Err("name and src_branch_id must differ".to_owned());
    }
    ready(|st| {
        if st.find(name).is_some() {
            return Err(format!("branch '{name}' already exists"));
        }
        if st.find(src).is_some_and(|b| b.status != ACTIVE) {
            return Err(format!("source branch '{src}' is not active"));
        }
        let ts = state::now();
        let b = Branch {
            name: name.to_owned(),
            src: src.to_owned(),
            mode,
            status: Job::Create.in_progress(),
            created_at: ts.clone(),
            updated_at: ts,
        };
        let out = b.to_json();
        st.branches.insert(name.to_owned(), b);
        let op = state::new_op(st, Job::Create, name);
        Ok(json!({ "branch": out, "operation_id": op }))
    })
}

/// Queues a reset or a delete of an existing, idle branch.
fn change(a: &Args, job: Job) -> Result<Value, String> {
    ready(|st| {
        let b = branch(st, a)?;
        if b.status != ACTIVE && b.status != FAILED {
            return Err(format!(
                "branch '{}' is {}; wait for its operation",
                b.name, b.status
            ));
        }
        b.status = job.in_progress();
        b.updated_at = state::now();
        let name = b.name.clone();
        let op = state::new_op(st, job, &name);
        Ok(st.ops[&op].to_json())
    })
}

fn create_branch_impl(args: &[InValue]) -> VdfReturn {
    reply(args, create)
}

fn list_branches_impl(args: &[InValue]) -> VdfReturn {
    reply(args, |_| {
        ready(|st| {
            Ok(json!({ "items": st.branches.values().map(Branch::to_json).collect::<Vec<_>>() }))
        })
    })
}

fn describe_branch_impl(args: &[InValue]) -> VdfReturn {
    reply(args, |a| ready(|st| Ok(branch(st, a)?.to_json())))
}

fn reset_branch_impl(args: &[InValue]) -> VdfReturn {
    reply(args, |a| change(a, Job::Reset))
}

fn delete_branch_impl(args: &[InValue]) -> VdfReturn {
    reply(args, |a| change(a, Job::Delete))
}

fn get_connection_string_impl(args: &[InValue]) -> VdfReturn {
    reply(args, |a| {
        let user = match opt_field(a, "user")? {
            None => String::new(),
            Some(u) => {
                if u.is_empty()
                    || !u
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
                {
                    return Err("user must be characters from A-Z, a-z, 0-9, _, . and -".to_owned());
                }
                format!("{u}@")
            }
        };
        ready(|st| {
            let port = st.port;
            let b = branch(st, a)?;
            Ok(json!({ "connection_string": format!("mysql://{user}127.0.0.1:{port}/{}", b.name) }))
        })
    })
}

fn get_operation_impl(args: &[InValue]) -> VdfReturn {
    reply(args, |a| {
        let id = field(a, "operation_id")?;
        ready(|st| {
            st.ops
                .get(id)
                .map(state::Operation::to_json)
                .ok_or_else(|| format!("operation '{id}' does not exist"))
        })
    })
}

static MANIFEST: LazyLock<String> = LazyLock::new(|| tools::manifest().to_string());

fn mcp_tools_impl(_args: &[InValue]) -> VdfReturn {
    VdfReturn::string(MANIFEST.as_str())
}

/// A branch row is about 300 bytes of JSON; this holds a few thousand.
const LIST_BUFFER: usize = 1 << 20;
const ONE_BUFFER: usize = 16384;
const TOOLS_BUFFER: usize = 16384;

villagesql::extension! {
    funcs: [
        villagesql::func!(create_branch_impl, "create_branch",
            [villagesql::Type::String] -> villagesql::Type::String, buffer_size: ONE_BUFFER),
        villagesql::func!(list_branches_impl, "list_branches",
            [villagesql::Type::String] -> villagesql::Type::String, buffer_size: LIST_BUFFER),
        villagesql::func!(describe_branch_impl, "describe_branch",
            [villagesql::Type::String] -> villagesql::Type::String, buffer_size: ONE_BUFFER),
        villagesql::func!(reset_branch_impl, "reset_branch",
            [villagesql::Type::String] -> villagesql::Type::String, buffer_size: ONE_BUFFER),
        villagesql::func!(delete_branch_impl, "delete_branch",
            [villagesql::Type::String] -> villagesql::Type::String, buffer_size: ONE_BUFFER),
        villagesql::func!(get_connection_string_impl, "get_connection_string",
            [villagesql::Type::String] -> villagesql::Type::String, buffer_size: ONE_BUFFER),
        villagesql::func!(get_operation_impl, "get_operation",
            [villagesql::Type::String] -> villagesql::Type::String, buffer_size: ONE_BUFFER),
        villagesql::func!(mcp_tools_impl, "mcp_tools",
            [] -> villagesql::Type::String, buffer_size: TOOLS_BUFFER),
    ],
    requires: [
        &WORKER,
        &SQL_QUERY,
    ]
}
