// The start code for `aft-pipe`, compiled into the program so that edits don't
// relink the library's users. main.rs names the same modules itself.
#[cfg(feature = "test-hooks")]
mod conformance_custody_gate;
#[cfg(feature = "test-hooks")]
mod conformance_read_gate;
mod dispatch;
mod doctor;
mod offline_manifest;
mod signals;
mod startup;
