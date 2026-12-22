use std::time::Duration;

use crate::bounded_io::{with_budget, Budget};

/// The fetch times the slow-call line reports, measured against local
/// servers that are slow in a known phase.
#[allow(hidden_glob_reexports)]
mod deadline_tests;
mod heading_tests;
mod redirect_tests;

/// Give each call its own budget so content assertions don't depend on how
/// quickly a loaded runner can connect to the fixture server.
fn with_fixture_budget<T>(call: impl FnOnce() -> T) -> T {
    with_budget(Some(Budget::after(Duration::from_secs(30))), call)
}
