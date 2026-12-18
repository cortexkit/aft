//! Record producers available to daemon tests without publishing new views.

use super::{
    aft_outline, aft_search, aft_zoom, bash_kill, bash_status, bash_watch, glob, grep, read,
};
use aft_tools::capture::Facts;
use cortexkit_role_tool_display::RecordSchema;
use serde_json::{json, Value};
use std::path::Path;

// The individual producers use these inputs as their stubs are replaced.
#[allow(dead_code)]
pub(in crate::subc::rich_ui) struct Build<'a> {
    pub body: &'a mut Value,
    pub arguments: &'a Value,
    pub root: &'a Path,
    pub facts: Option<Facts>,
    pub detail_limit: usize,
    pub error: bool,
    pub consent_denied: bool,
}

impl Build<'_> {
    pub(super) fn stub(self) -> Option<Value> {
        if self.error {
            if self.consent_denied {
                self.body["reason"] = json!("consent");
            }
            None
        } else {
            (self.detail_limit >= 2).then(|| json!({}))
        }
    }
}

#[derive(Clone, Copy)]
pub(in crate::subc::rich_ui) struct Entry {
    pub schema: fn() -> RecordSchema,
    pub build: fn(Build<'_>) -> Option<Value>,
}

macro_rules! entry {
    ($tool:ident) => {
        Entry {
            schema: $tool::schema,
            build: $tool::build,
        }
    };
}

pub(in crate::subc::rich_ui) fn lookup(tool: &str) -> Option<Entry> {
    Some(match tool {
        "read" => entry!(read),
        "grep" => entry!(grep),
        "aft_search" | "search" => entry!(aft_search),
        "glob" => entry!(glob),
        "aft_outline" | "outline" => entry!(aft_outline),
        "aft_zoom" | "zoom" => entry!(aft_zoom),
        "bash_status" => entry!(bash_status),
        "bash_watch" => entry!(bash_watch),
        "bash_kill" => entry!(bash_kill),
        _ => return None,
    })
}

pub fn pin(tool: &str) -> String {
    format!("aft-test-record:{tool}:1")
}
