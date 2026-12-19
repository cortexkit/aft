//! Shell call arguments shared by unit tests and the consent suite.

use serde_json::{json, Value};

pub fn shell_fixture_arguments(name: &str, mut arguments: Value) -> Value {
    if let Some(args) = arguments.as_object_mut().filter(|_| name == "bash") {
        args.entry("description")
            .or_insert_with(|| json!("Run the shell fixture"));
    }
    arguments
}
