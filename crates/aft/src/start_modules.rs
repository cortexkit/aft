// Compile startup into each program so edits do not relink library consumers.
#[cfg(feature = "test-hooks")]
mod conformance_custody_gate;
#[cfg(feature = "test-hooks")]
mod conformance_read_gate;
mod dispatch;
mod doctor;
mod offline_manifest;
mod signals;
mod startup;
