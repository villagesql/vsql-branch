// vsql-branch — database branching for MySQL on a local VillageSQL server.
// Copyright (C) 2026 VillageSQL. Licensed under GPL-2.0.

//! The state that the SQL functions and the background worker share: the branch
//! registry, the operations, and the queue of work for the worker.
//!
//! The SQL functions cannot run SQL (a `sql_query` session opens only on the
//! worker thread), so they read and change this state only. The worker mirrors
//! the registry to the `vsql_branches.branches` table.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

/// The database that holds the branch registry.
pub const REGISTRY_DB: &str = "vsql_branches";

/// Databases that are never a source or a branch.
const RESERVED: &[&str] = &[
    "mysql",
    "sys",
    "information_schema",
    "performance_schema",
    "villagesql",
    REGISTRY_DB,
];

/// MySQL's limit on the length of a database name.
const MAX_NAME_LEN: usize = 64;

/// Finished operations are dropped once this many operations are kept.
const MAX_OPS: usize = 10_000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    SchemaOnly,
    Data,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::SchemaOnly => "schema-only",
            Mode::Data => "data",
        }
    }

    pub fn parse(s: &str) -> Option<Mode> {
        match s {
            "schema-only" => Some(Mode::SchemaOnly),
            "data" => Some(Mode::Data),
            _ => None,
        }
    }
}

/// Branch status. `pending`, `active` and `deleting` are the cloud's values;
/// `failed` is local, for a branch whose database is gone after a failed reset.
pub const PENDING: &str = "pending";
pub const ACTIVE: &str = "active";
pub const DELETING: &str = "deleting";
pub const FAILED: &str = "failed";

/// Operation state, as the cloud names it. `pending` and `failed` above are the
/// other two.
pub const RUNNING: &str = "running";
pub const SUCCEEDED: &str = "succeeded";

#[derive(Clone)]
pub struct Branch {
    pub name: String,
    pub src: String,
    pub mode: Mode,
    pub status: &'static str,
    pub created_at: String,
    pub updated_at: String,
}

impl Branch {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.name,
            "name": self.name,
            "src_branch_id": self.src,
            "mode": self.mode.as_str(),
            "status": self.status,
            "database": self.name,
            "created_at": self.created_at,
            "updated_at": self.updated_at,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Job {
    Create,
    Reset,
    Delete,
}

impl Job {
    /// The operation `type`. `branch_create` and `branch_delete` are the cloud's
    /// names; the cloud restores a branch from a snapshot, so `branch_reset` is local.
    fn as_str(self) -> &'static str {
        match self {
            Job::Create => "branch_create",
            Job::Reset => "branch_reset",
            Job::Delete => "branch_delete",
        }
    }

    /// The branch status while this job is queued or running.
    pub fn in_progress(self) -> &'static str {
        match self {
            Job::Create | Job::Reset => PENDING,
            Job::Delete => DELETING,
        }
    }
}

pub struct Operation {
    pub id: String,
    pub job: Job,
    pub branch: String,
    pub state: &'static str,
    pub failure_message: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl Operation {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "type": self.job.as_str(),
            "branch_id": self.branch,
            "state": self.state,
            "failure_message": self.failure_message,
            "created_at": self.created_at,
            "updated_at": self.updated_at,
        })
    }

    pub fn finish(&mut self, result: Result<(), String>) {
        self.state = if result.is_ok() { SUCCEEDED } else { FAILED };
        self.failure_message = result.err();
        self.updated_at = now();
    }
}

#[derive(Default)]
pub struct State {
    /// True while the worker runs and has loaded the registry.
    pub ready: bool,
    pub port: u32,
    pub branches: BTreeMap<String, Branch>,
    pub ops: HashMap<String, Operation>,
    pub queue: VecDeque<String>,
}

impl State {
    /// A branch whose name matches `name` in any letter case. Database names
    /// ignore case on macOS, so two branches must not differ only in case.
    pub fn find(&self, name: &str) -> Option<&Branch> {
        self.branches
            .values()
            .find(|b| b.name.eq_ignore_ascii_case(name))
    }
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Default::default);

/// Runs `f` on the shared state. A panic on another thread while it held the
/// lock leaves the state usable, so the lock is recovered rather than refused.
pub fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    f(&mut STATE.lock().unwrap_or_else(PoisonError::into_inner))
}

/// The current UTC time as RFC 3339 with whole seconds, such as
/// `2026-11-16T17:46:08Z`.
pub fn now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format_time(secs)
}

fn format_time(secs: u64) -> String {
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Converts days since 1970-01-01 to a civil date, by Howard Hinnant's
    // days_from_civil inverse, with eras of 400 years starting on March 1.
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Whether `s` has the form that `now` writes. Times from the registry table
/// go back into SQL text, so anything else is refused.
pub fn is_time(s: &str) -> bool {
    const SHAPE: &[u8] = b"dddd-dd-ddTdd:dd:ddZ";
    s.len() == SHAPE.len()
        && s.bytes().zip(SHAPE).all(|(b, &p)| {
            if p == b'd' {
                b.is_ascii_digit()
            } else {
                b == p
            }
        })
}

pub fn new_op(state: &mut State, job: Job, branch: &str) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    if state.ops.len() >= MAX_OPS {
        state
            .ops
            .retain(|_, op| op.state == PENDING || op.state == RUNNING);
    }
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let id = format!(
        "op_{millis:x}{:04x}",
        SEQ.fetch_add(1, Ordering::Relaxed) & 0xffff
    );
    let ts = now();
    state.ops.insert(
        id.clone(),
        Operation {
            id: id.clone(),
            job,
            branch: branch.to_owned(),
            state: PENDING,
            failure_message: None,
            created_at: ts.clone(),
            updated_at: ts,
        },
    );
    state.queue.push_back(id.clone());
    id
}

/// True when every character is A-Z, a-z, 0-9 or _. Such a name is safe in SQL
/// text and is stored on disk under the same file name.
pub fn is_plain(name: &str) -> bool {
    name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Checks a database or branch name. The worker puts a name that passes this
/// check into SQL text, so this check is the guard against SQL injection.
pub fn check_name(field: &str, name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > MAX_NAME_LEN || !is_plain(name) {
        return Err(format!(
            "{field} must be 1 to {MAX_NAME_LEN} characters from A-Z, a-z, 0-9 and _"
        ));
    }
    if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(name)) {
        return Err(format!("{field} '{name}' is a system database"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_time_matches_rfc3339() {
        for (secs, text) in [
            (0, "1970-01-01T00:00:00Z"),
            (946_641_600, "1999-12-31T12:00:00Z"),
            (951_868_799, "2000-02-29T23:59:59Z"),
            (1_794_851_168, "2026-11-16T17:46:08Z"),
            (4_107_542_400, "2100-03-01T00:00:00Z"),
        ] {
            assert_eq!(format_time(secs), text);
            assert!(is_time(text));
        }
    }

    #[test]
    fn is_time_refuses_other_text() {
        for text in [
            "",
            "2026-11-16 17:46:08",
            "2026-11-16T17:46:08.5Z",
            "2026-11-16T17:46:0'Z",
        ] {
            assert!(!is_time(text));
        }
    }
}
