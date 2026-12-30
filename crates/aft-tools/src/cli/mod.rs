pub mod backups;
pub mod clean_local_model;
pub mod clean_old;
pub mod doctor_disk_space;
pub mod doctor_index_pauses;
pub mod fix_config;
pub mod grammar_smoke;
pub mod help;
pub mod index;
mod management;
pub mod probe_login_shell_path;
// Compiled everywhere: the memory census view has no OS dependency, and the
// CPU sampler (`sample`/`atos` on macOS, `perf`/`addr2line` on Linux) refuses
// by name at runtime where it is unsupported.
pub mod profile;
pub mod sandbox_launch;
pub mod setup;
pub mod warmup;
