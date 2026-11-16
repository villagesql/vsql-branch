// vsql-branch — database branching for MySQL on a local VillageSQL server.
// Copyright (C) 2026 VillageSQL. Licensed under GPL-2.0.

//! The MCP tool list that `mcp_tools()` returns. An MCP server that reads it
//! runs a tool call as `SELECT vsql_branch.<handler>(<arguments as JSON>)`.
//!
//! The tool names follow the names planned for the VillageSQL Cloud MCP server,
//! which are not fixed yet. Change a `name` here when they are; the `handler`
//! is the SQL function name and does not change with it.

use serde_json::{json, Value};

use crate::state::Mode;

fn branch_id() -> Value {
    json!({
        "type": "object",
        "properties": {
            "branch_id": { "type": "string", "description": "The branch name" }
        },
        "required": ["branch_id"]
    })
}

pub fn manifest() -> Value {
    let mut with_user = branch_id();
    with_user["properties"]["user"] =
        json!({ "type": "string", "description": "MySQL account name to put in the URL" });
    json!([
        {
            "name": "create_branch",
            "handler": "create_branch",
            "kind": "write",
            "description": "Create a branch: a new database on this server that copies a source \
                database. Returns an operation_id at once; call get_operation until its state \
                is succeeded or failed. mode schema-only (the default) copies tables, views and \
                triggers with no rows; mode data also copies the rows.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Branch name, which is also the new database name. A-Z, a-z, 0-9 and _ only" },
                    "src_branch_id": { "type": "string", "description": "The database to copy" },
                    "mode": {
                        "type": "string",
                        "enum": [Mode::SchemaOnly.as_str(), Mode::Data.as_str()],
                        "default": Mode::SchemaOnly.as_str()
                    }
                },
                "required": ["name", "src_branch_id"]
            }
        },
        {
            "name": "list_branches",
            "handler": "list_branches",
            "kind": "read",
            "description": "List every branch with its source, mode and status.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "describe_branch",
            "handler": "describe_branch",
            "kind": "read",
            "description": "Show one branch: source, mode, status, created time and database name.",
            "inputSchema": branch_id()
        },
        {
            "name": "reset_branch",
            "handler": "reset_branch",
            "kind": "write",
            "description": "Make a branch match its source again, in the branch's mode. Every \
                change made on the branch is lost. Returns an operation; call get_operation \
                until it is done.",
            "inputSchema": branch_id()
        },
        {
            "name": "delete_branch",
            "handler": "delete_branch",
            "kind": "write",
            "description": "Drop the branch database and remove the branch. Returns an \
                operation; call get_operation until it is done.",
            "inputSchema": branch_id()
        },
        {
            "name": "get_connection_string",
            "handler": "get_connection_string",
            "kind": "read",
            "description": "Return a MySQL URL that points at the branch database.",
            "inputSchema": with_user
        },
        {
            "name": "get_operation",
            "handler": "get_operation",
            "kind": "read",
            "description": "Show an operation that create_branch, reset_branch or delete_branch \
                started. state is pending, running, succeeded or failed; failure_message says \
                why a failed operation failed.",
            "inputSchema": {
                "type": "object",
                "properties": { "operation_id": { "type": "string" } },
                "required": ["operation_id"]
            }
        }
    ])
}
