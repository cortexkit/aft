#![cfg_attr(not(test), deny(clippy::disallowed_methods))]

#[cfg(test)]
mod cause_catalog_tests;
#[cfg(feature = "test-hooks")]
mod conformance_custody_gate;
#[cfg(feature = "test-hooks")]
mod conformance_read_gate;
mod doctor;
mod offline_manifest;
mod standalone_database_retry;
mod standalone_input;

#[cfg(test)]
mod backup_bookkeeping_dispatch_tests;
#[cfg(all(test, unix))]
mod judged_request_tests;
#[cfg(all(test, target_os = "linux"))]
mod network_share_matrix_tests;

/// Every heap allocation of the binary passes through the tracer, which
/// names the operation behind a large allocation or a burst of many.
#[global_allocator]
static GLOBAL_ALLOCATOR: aft::alloc_trace::TracingAllocator = aft::alloc_trace::TracingAllocator;

#[cfg(all(test, target_os = "linux"))]
#[path = "alloc_trace/linux_allocator_tests.rs"]
mod linux_allocator_tests;

// The tests read frames back through the unix loader, and only unix
// targets record frames at all.
#[cfg(all(test, unix))]
#[path = "alloc_trace/process_tests.rs"]
mod alloc_trace_process_tests;

#[cfg(test)]
#[path = "../tests/helpers/context_storage.rs"]
mod context_storage;

#[cfg(test)]
#[path = "../tests/helpers/executable_cache.rs"]
mod executable_cache;

#[cfg(test)]
mod test_env {
    use std::sync::{Mutex, MutexGuard, OnceLock};

    static PROCESS_ENV_MUTEX: OnceLock<Mutex<()>> = OnceLock::new();

    pub(crate) fn process_env_lock() -> MutexGuard<'static, ()> {
        PROCESS_ENV_MUTEX
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

use aft::bash_background::BgTaskRegistry;
use aft::config::Config;
use aft::context::{App, AppContext, SemanticIndexStatus};
use aft::log_ctx;
use aft::lsp::{child_registry::LspChildRegistry, manager::RustAnalyzerSession};
use aft::protocol::{EchoParams, PushFrame, RawRequest, Response};
use aft::response_finalize::{DispatchOutcome, PendingResponse, PendingResponses};
use aft::runtime_registry::RuntimeRegistry;
use aft_tools::cli;
use standalone_database_retry::ParkedDatabaseRetry;
use standalone_input::{
    HeldInput, InputBudget, InputFrame, OversizedLine, MAX_HELD_BYTES, MAX_HELD_ITEMS,
    MAX_LINE_BYTES, MAX_RETAINED_BYTES, MAX_RETAINED_ITEMS,
};
use std::collections::VecDeque;
#[cfg(test)]
use std::io::BufRead;
use std::io::{self, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

/// Exit status for a daemon connection that ended without a Goodbye. Non-zero so
/// the supervisor respawns the module (it reads exit 0 as a stop request and
/// never respawns), distinct from 1 (attach/auth failure) and 2 (usage).
const SUBC_CONNECTION_LOST_EXIT_CODE: i32 = 3;
/// Distinct from a lost connection so the supervisor's ledger separates "the
/// daemon went away" from "a worker panicked"; both must respawn.
const SUBC_ACTOR_FATAL_EXIT_CODE: i32 = 4;
/// Cap on a request parse error's text in the log. serde's message is normally
/// a short position report, but a type mismatch quotes the offending value.
const PARSE_ERROR_LOG_BYTES: usize = 200;

fn uses_subc_stderr(first_arg: Option<&str>, has_connection_file: bool) -> bool {
    has_connection_file && !matches!(first_arg, Some("profile" | "warmup"))
}

#[cfg(target_os = "linux")]
fn enable_server_allocator_background_threads() {
    // jemalloc already applies MALLOC_CONF at startup. Its read-only option
    // cannot distinguish an explicit false from the default, so check for the
    // override before changing the live setting. Leave the measured decay
    // defaults alone.
    if std::env::var_os("MALLOC_CONF").is_some_and(|conf| {
        conf.as_encoded_bytes()
            .split(|&byte| byte == b',')
            .any(|option| option == b"background_thread:false")
    }) {
        return;
    }
    if let Err(error) = tikv_jemalloc_ctl::background_thread::write(true) {
        aft::logging::write_stderr_diagnostic(
            log::Level::Warn,
            &format!("cannot enable jemalloc background threads: {error}"),
        );
    }
}

#[cfg(test)]
mod stderr_mode_tests {
    use super::uses_subc_stderr;

    #[test]
    fn logger_mode_follows_transport_and_preserves_early_cli_precedence() {
        assert!(uses_subc_stderr(Some("--subc"), true));
        assert!(uses_subc_stderr(Some("--subc=connection.json"), true));
        assert!(!uses_subc_stderr(None, false));
        assert!(!uses_subc_stderr(Some("profile"), true));
        assert!(!uses_subc_stderr(Some("warmup"), true));
    }
}

/// Shared wait budget for durable-file and stderr flushing on error exits.
const DURABLE_LOG_EXIT_FLUSH: Duration = Duration::from_secs(2);

/// Flush the logs before `process::exit`, which skips every destructor
/// and would otherwise drop the lines still queued for the log writer: the
/// ones that explain the exit.
fn exit_after_log_flush(code: i32) -> i32 {
    let started = Instant::now();
    aft::logging::flush_durable_log(DURABLE_LOG_EXIT_FLUSH);
    aft::logging::flush_stderr_on_exit(DURABLE_LOG_EXIT_FLUSH.saturating_sub(started.elapsed()));
    aft::pinned_executable::cleanup_at_exit();
    code
}

/// Runs a one-shot subcommand that can start ONNX Runtime work (`warmup` and
/// `index` fill meaning-search data) and ends the process with the code
/// it returns. Every such subcommand must end through this function.
///
/// When the command's own work is done, a background thread can still be
/// inside ONNX Runtime: a meaning-search fill creating its embedding session,
/// for example. Returning from `main` or calling `process::exit` runs ONNX
/// Runtime's C++ static destructors underneath that thread, and the process
/// dies with SIGSEGV after its output is complete. So, as the standalone and
/// supervised shutdowns do, this first refuses new ONNX Runtime work and waits
/// for the work in flight, then ends without native teardown if that work
/// does not finish in time.
///
/// Code 0 returns so the caller can return from `main` as before; any other
/// code exits here.
fn run_ort_capable_command(command: impl FnOnce() -> i32) {
    #[cfg(feature = "test-hooks")]
    hold_ort_section_at_exit_for_test();
    let code = command();
    if code == 0 {
        aft::ort_lifecycle::quiesce_before_return(0);
        return;
    }
    aft::ort_lifecycle::exit_process(code)
}

/// Opens an ONNX Runtime section on a background thread before the command
/// runs and holds it, so an exit test can see whether the command's end waits
/// for it on either exit path, without loading ONNX Runtime or depending on
/// when a fill runs. Set `AFT_TEST_HOLD_ORT_SECTION_AT_EXIT` to a folder: the
/// thread writes `entered` there once the section is open, waits until
/// `release` exists, and writes `left` just before it leaves the section. A
/// process that ends without waiting never writes `left`.
#[cfg(feature = "test-hooks")]
fn hold_ort_section_at_exit_for_test() {
    let Some(dir) =
        std::env::var_os("AFT_TEST_HOLD_ORT_SECTION_AT_EXIT").map(std::path::PathBuf::from)
    else {
        return;
    };
    let (opened_tx, opened_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let Some(_section) = aft::ort_lifecycle::enter() else {
            return;
        };
        let _ = std::fs::write(dir.join("entered"), b"");
        let _ = opened_tx.send(());
        while !dir.join("release").exists() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = std::fs::write(dir.join("left"), b"");
    });
    // The section must be open before the command can finish.
    let _ = opened_rx.recv();
}

fn hold_process_storage_lease(
    invocation: &cli::help::Invocation<'_>,
) -> Arc<aft::root_cache::ProcessStorageLease> {
    let storage = aft::bash_background::storage_dir(None);
    aft::root_cache::acquire_daemon_storage_lease(&storage).unwrap_or_else(|error| {
        invocation.report_error(
            format_args!(
                "cannot acquire storage lease for {}: {error}",
                storage.display()
            ),
            false,
        );
        std::process::exit(1);
    })
}

#[cfg(debug_assertions)]
fn storage_lease_exit_probe() {
    let Some(path) =
        std::env::var_os("AFT_TEST_STORAGE_LEASE_EXIT_PROBE").map(std::path::PathBuf::from)
    else {
        return;
    };
    std::fs::write(&path, b"exit tail").expect("write storage lease exit probe");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !path.with_extension("release").is_file() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn initialize_global_rayon_pool() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        // Names only help profiling, so never fail startup over them: if
        // something already used Rayon, its unnamed pool keeps working.
        if let Err(error) = rayon::ThreadPoolBuilder::new()
            .thread_name(|index| format!("aft-rayon-{index}"))
            .build_global()
        {
            aft::logging::write_stderr_diagnostic(
                log::Level::Warn,
                &format!("Rayon pool already started; its threads stay unnamed: {error}"),
            );
        }
    });
}

#[cfg(test)]
mod rayon_thread_tests {
    #[test]
    fn global_rayon_worker_names() {
        const CHILD: &str = "AFT_RAYON_NAME_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            super::initialize_global_rayon_pool();
            super::initialize_global_rayon_pool();
            let names = rayon::broadcast(|_| {
                assert!(rayon::current_thread_index().is_some());
                std::thread::current().name().unwrap_or("").to_owned()
            });
            assert!(!names.is_empty());
            for name in names {
                assert!(name.starts_with("aft-rayon-"), "worker name: {name:?}");
            }
            return;
        }

        // Rayon cannot reset a process-global pool, so other parallel tests
        // must not be able to initialize it before the startup hook is tested.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "rayon_thread_tests::global_rayon_worker_names",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[cfg(test)]
mod db_unit_test_fence {
    extern "C" fn enable() {
        aft::db::enable_binary_unit_test_fence();
    }

    // The bin unit harness replaces main and links the library without cfg(test).
    #[used]
    #[cfg_attr(target_os = "linux", link_section = ".init_array")]
    #[cfg_attr(target_os = "macos", link_section = "__DATA,__mod_init_func")]
    #[cfg_attr(windows, link_section = ".CRT$XCU")]
    static ENABLE_DB_FENCE: extern "C" fn() = enable;

    #[test]
    #[should_panic(expected = "test context cannot use the live default AFT storage root")]
    fn bin_database_test_fence_rejects_live_storage_before_open() {
        let live = aft_base::test_storage::live_storage_roots();
        let _ = aft::db::open(&live[0].join("aft.db"));
    }
}

fn is_local_secret_helper_invocation(
    program: &std::ffi::OsStr,
    first_arg: Option<&std::ffi::OsStr>,
) -> bool {
    std::path::Path::new(program)
        .file_name()
        .is_some_and(|name| name == std::ffi::OsStr::new("aft-local-secret-helper"))
        || first_arg == Some(std::ffi::OsStr::new("local-secret-helper"))
}

#[cfg(test)]
mod local_secret_helper_dispatch_tests {
    use super::is_local_secret_helper_invocation;
    use std::ffi::OsStr;
    use std::path::Path;

    #[test]
    fn explicit_helper_entry_requires_the_first_argument() {
        let program = OsStr::new("aft");
        assert!(is_local_secret_helper_invocation(
            program,
            Some(OsStr::new("local-secret-helper"))
        ));
        assert!(!is_local_secret_helper_invocation(program, None));
        for arg in ["--version", "sandbox-launch", "--local-secret-helper"] {
            assert!(!is_local_secret_helper_invocation(
                program,
                Some(OsStr::new(arg))
            ));
        }
    }

    #[test]
    fn askpass_entry_uses_the_program_basename_not_the_prompt() {
        for program in [
            Path::new("aft-local-secret-helper").to_path_buf(),
            Path::new("helpers").join("aft-local-secret-helper"),
        ] {
            for first_arg in [
                None,
                Some(OsStr::new("Password:")),
                Some(OsStr::new("--version")),
            ] {
                assert!(is_local_secret_helper_invocation(
                    program.as_os_str(),
                    first_arg
                ));
            }
        }
        assert!(!is_local_secret_helper_invocation(
            Path::new("aft-local-secret-helper").join("aft").as_os_str(),
            Some(OsStr::new("Password:"))
        ));
    }
}

/// Stack for the thread that runs AFT's entry point and the standalone request
/// loop. The loop handles every tool call itself, including compiling and
/// running downloaded WebAssembly grammars, which needs several MiB of stack
/// for a large grammar. Linux and macOS give the process main thread 8 MiB, but
/// Windows gives it only 1 MiB, so the same request ended the process there
/// with a stack overflow. Executor workers use the same 8 MiB.
const ENTRY_THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;

fn main() -> std::process::ExitCode {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(code) = aft::local_secret::program_door::dispatch_shim(std::env::args_os()) {
        std::process::exit(code);
    }
    #[cfg(unix)]
    {
        let mut args = std::env::args_os().skip(1);
        if args
            .next()
            .is_some_and(|arg| arg == aft::local_secret::program_door::SUPERVISOR_ARG)
            && args.next().is_none()
        {
            // Linux's parent-death signal follows the thread that forks the
            // program; its supervisor stays on the process's main thread.
            std::process::exit(aft::local_secret::program_door::run_supervisor());
        }
    }
    #[cfg(unix)]
    {
        use aft::local_secret::output_reader;
        let mut args = std::env::args_os().skip(1);
        if args
            .next()
            .is_some_and(|arg| arg == output_reader::ENTRY_ARG)
        {
            return output_reader::run_entry(args);
        }
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use aft::local_secret::program_input;
        let mut args = std::env::args_os().skip(1);
        if args
            .next()
            .is_some_and(|arg| arg == program_input::ENTRY_ARG)
        {
            return program_input::run_entry(args);
        }
        let mut args = std::env::args_os().skip(1);
        if args.next().is_some_and(|arg| arg == "sandbox-launch")
            && args.any(|arg| arg == "--")
            && args.next().is_some()
            && args
                .next()
                .is_some_and(|arg| arg == program_input::ENTRY_ARG)
        {
            // The caller must be able to follow the launcher's PID through
            // exec. Replacing the process from a secondary thread can make
            // that PID disappear from the process filesystem, even though
            // the target runs.
            return run_entry();
        }
    }
    aft_base::awake_time::mark_process_start();
    #[cfg(windows)]
    clear_stdio_inheritance();
    // Run everything on a thread with an explicit stack size, so every platform
    // gives a request the same stack instead of the operating system's
    // main-thread default. The name stays "main" so panic messages and logs
    // read the same as before.
    let entry = thread::Builder::new()
        .name("main".to_string())
        .stack_size(ENTRY_THREAD_STACK_BYTES)
        .spawn(run_entry)
        .expect("spawn AFT entry thread");
    match entry.join() {
        Ok(code) => code,
        // The panic hook already reported it on the entry thread; unwinding
        // here keeps the exit status of a panicking `main`.
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

#[cfg(windows)]
fn clear_stdio_inheritance() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{
        SetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
    };

    // On Windows a subprocess can inherit AFT's original protocol pipes even
    // when it gets different standard handles. A detached task holding a
    // writer then prevents the client from seeing EOF after AFT exits. Change
    // the flags before launching children; explicitly inherited stdio still
    // works because Command duplicates the handles for that child.
    for (name, handle) in [
        ("stdin", io::stdin().as_raw_handle()),
        ("stdout", io::stdout().as_raw_handle()),
        ("stderr", io::stderr().as_raw_handle()),
    ] {
        if !handle.is_null()
            && handle != INVALID_HANDLE_VALUE
            && unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0
        {
            let error = io::Error::last_os_error();
            aft::logging::write_stderr_diagnostic(
                log::Level::Warn,
                &format!("could not prevent {name} handle inheritance: {error}"),
            );
        }
    }
}

fn run_entry() -> std::process::ExitCode {
    let mut argv = std::env::args_os();
    let executable = argv.next().unwrap_or_default();
    let args: Vec<_> = argv.collect();
    #[cfg(target_os = "macos")]
    if args.first().is_some_and(|arg| arg == "--guarded-search") {
        return cli::sandbox_launch::guarded_search::run(&args[1..]);
    }
    // sudo askpass receives only the prompt as an argument, so it selects the
    // helper by executable name instead of the explicit helper-mode token.
    // Check before argument parsing, which would reject the prompt as a command.
    if is_local_secret_helper_invocation(&executable, args.first().map(|arg| arg.as_os_str())) {
        std::process::exit(1);
    }
    // Both GitHub CLI entry points give the shim the entire argument list,
    // including help and flags that look like AFT options.
    let invocation = if aft::gh_shim::is_shim_invocation(&executable, &args) {
        None
    } else {
        let invocation = cli::help::Invocation::parse(&args);
        if let Some(code) = invocation.early_exit() {
            std::process::exit(code);
        }
        if invocation.version_requested() {
            cortexkit_cli_output::outln!("aft {}", env!("CARGO_PKG_VERSION"));
            return std::process::ExitCode::SUCCESS;
        }
        if invocation.path() == "--causes" {
            print_document(&doctor::cause_list().to_json());
            return std::process::ExitCode::SUCCESS;
        }
        if invocation.path() == "--manifest" {
            let manifest = offline_manifest::build(
                option_env!("AFT_BUILD_GIT_SHA"),
                option_env!("AFT_BUILD_GIT_SHA_ABSENCE_REASON"),
            );
            let manifest = serde_json::to_string(&manifest).expect("serialize AFT manifest");
            print_document(&format!("{manifest}\n"));
            return std::process::ExitCode::SUCCESS;
        }
        if invocation.is_doctor() {
            return doctor::run(&args[1..]);
        }
        Some(invocation)
    };
    run(invocation);
    std::process::ExitCode::SUCCESS
}

/// Runs the `aft cache <subcommand>` group without starting the application.
///
/// `Invocation::parse` already consumes `aft cache <subcommand>`, so each
/// subcommand skips the three leading words (binary, `cache`, subcommand).
/// Bare `aft cache` never reaches here (early exit prints its help first);
/// it prints the group help again as a backstop.
fn run_cache_command(path: &str, argv: Vec<std::ffi::OsString>) -> i32 {
    match path {
        "cache clean-old" => cli::clean_old::run(argv.into_iter().skip(3).collect()),
        "cache clean-local-model" => {
            cli::clean_local_model::run(argv.into_iter().skip(3).collect())
        }
        _ => {
            cli::help::print_usage("cache");
            0
        }
    }
}

/// Print a document that another program reads. It exits with an error if the
/// document can't be handed over.
fn print_document(document: &str) {
    if let Err(error) = cortexkit_cli_output::write_all(document.as_bytes()) {
        cortexkit_cli_output::errln!("aft: could not write the output: {error}");
        std::process::exit(1);
    }
}

fn run(invocation: Option<cli::help::Invocation<'_>>) {
    // Both providers can be linked; select AWS-LC before any client is built.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    aft::memory::profile::publish(None);
    #[cfg(feature = "test-hooks")]
    aft::grammar::initialize_test_identity();
    aft::commands::policy_environment::register();
    aft::reader_floor::register_cache_hooks();
    aft::commands::register_external_search();
    // Take the daemon handoff before any threads or children start. Standalone
    // mode never touches the inherited descriptors.
    let subc_connection_file = invocation
        .as_ref()
        .and_then(cli::help::Invocation::subc_connection_file)
        .map(std::path::Path::to_path_buf);
    // Startup can stop before the logger exists. Opt-in test diagnostics go
    // straight to stderr so the supervisor fixture can retain the last phase.
    let trace_subc_startup = cfg!(debug_assertions)
        && subc_connection_file.is_some()
        && std::env::var_os("AFT_TEST_SUBC_STARTUP_TRACE").is_some();
    let startup_started = Instant::now();
    let startup_phase = |phase: &str| {
        if trace_subc_startup {
            aft::logging::write_stderr_diagnostic(
                log::Level::Info,
                &format!(
                    "startup pid={} phase={phase} elapsed_ms={}",
                    std::process::id(),
                    startup_started.elapsed().as_millis()
                ),
            );
        }
    };
    #[cfg(feature = "test-hooks")]
    startup_phase(if aft::db::binary_unit_test_fence_enabled() {
        "unit_test_db_fence_enabled"
    } else {
        "unit_test_db_fence_disabled"
    });
    let registration = if subc_connection_file.is_some() {
        startup_phase("nonce_capture_start");
        let registration = match aft::subc::AdoptedRegistration::adopt() {
            Ok(registration) => registration,
            Err(error) => {
                aft::logging::write_stderr_diagnostic(log::Level::Error, &error.to_string());
                std::process::exit(1);
            }
        };
        if registration.is_none() {
            aft::launch_nonce::capture_at_startup();
        }
        startup_phase("nonce_capture_done");
        registration
    } else {
        None
    };
    // Only the binary embeds the per-commit revision. Declare it before CLI
    // dispatch or the subc HELLO can request the library's build provenance.
    assert!(
        aft::launch_nonce::initialize_binary_build_revision(option_env!("AFT_BUILD_GIT_SHA")),
        "build provenance was already declared before binary startup"
    );

    // Record ORT_DYLIB_PATH as the spawner passed it, before anything in this
    // process can export its own value: only a spawn-time value is an operator
    // override of the ONNX Runtime library pin.
    aft_index::ort_pin::capture_spawn_ort_dylib_path();

    let Some(invocation) = invocation else {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        aft::gh_shim::native_guard::install_program_door(
            aft::local_secret::program_door::dispatch_managed_gh,
        );
        std::process::exit(aft::gh_shim::run_from_env());
    };

    // Confinement must be installed before logging, PATH discovery, or
    // application threads. Target arguments such as
    // `--version` belong to the command after `--`, not to AFT itself.
    if matches!(
        invocation.path(),
        "sandbox-launch" | "sandbox-launch --support"
    ) {
        let args = std::env::args_os().skip(2).collect::<Vec<_>>();
        match cli::sandbox_launch::run(args) {
            Ok(()) => return,
            Err(error) => {
                invocation.report_error(&error, error.exit_code() == 2);
                std::process::exit(error.exit_code());
            }
        }
    }

    // The detached helper must not initialize PATH: it probes in its own
    // process and writes a cache for a later serving process to apply.
    if invocation.path() == "--probe-login-shell-path" {
        let args = std::env::args_os().skip(2).collect::<Vec<_>>();
        match cli::probe_login_shell_path::parse_cache_path(args) {
            Ok(cache_path) => {
                if let Err(error) = aft::effective_path::refresh_login_shell_path_cache(&cache_path)
                {
                    eprintln!("{error}");
                    std::process::exit(1);
                }
                return;
            }
            Err(error) => {
                invocation.report_error(error, true);
                std::process::exit(2);
            }
        }
    }

    // `--formats` reports the highest on-disk format version of every store
    // this build reads. Placement compares it with the storage root's reader
    // floor, so it must stay side-effect free: no storage, no logging, no
    // PATH probe.
    if invocation.path() == "--formats" {
        print_document(&format!("{}\n", aft::persisted_format::formats_json()));
        return;
    }

    // Serving and maintenance modes hold their startup executable open now
    // (macOS): a build's resume checkpoints are tied to the running image,
    // which must be read before an upgrade replaces it at the same path.
    aft::pinned_executable::capture_at_startup();
    startup_phase("executable_source_captured");

    // The index command is a serial CLI handoff: it performs one finite
    // snapshot and exits before logging, the App, runtime registry, or subc
    // scheduler can establish any standing actor or future maintenance work.
    if invocation.path() == "index" {
        let _process_storage_lease = hold_process_storage_lease(&invocation);
        let args = std::env::args_os().skip(2).collect::<Vec<_>>();
        // Offline semantic collection can use Rayon. This branch exits without
        // running the server's later process-environment mutations.
        initialize_global_rayon_pool();
        return run_ort_capable_command(|| match cli::index::run(args) {
            Ok(exit) => exit.code(),
            Err(error) => {
                eprintln!("{error}");
                1
            }
        });
    }

    if invocation.path() == "grammar-smoke" {
        match cli::grammar_smoke::run(std::env::args_os().skip(2).collect()) {
            Ok(()) => return,
            Err(cli::grammar_smoke::Error::Text(error)) => invocation.report_error(error, true),
            Err(cli::grammar_smoke::Error::Parse(error)) => eprintln!("{error}"),
        }
        std::process::exit(1);
    }

    // `aft setup` prints the feature plan (stdout must stay pure JSON) or
    // writes the user's base choices, then exits. Like `index`, it runs
    // before logging and never starts the application.
    if invocation.path() == "setup" {
        let args = std::env::args_os().skip(2).collect::<Vec<_>>();
        match cli::setup::run(args) {
            Ok(()) => return,
            Err(error) => {
                invocation.report_error(&error, error.show_help());
                std::process::exit(error.exit_code());
            }
        }
    }

    // Measure disk space without starting the app or opening any stores.
    if invocation.path() == "doctor-disk-space" {
        let roots = std::env::args_os().skip(2).map(std::path::PathBuf::from);
        match cli::doctor_disk_space::run(roots) {
            Ok(()) => return,
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
    }
    if invocation.path() == "doctor-index-pauses" {
        match cli::doctor_index_pauses::run() {
            Ok(()) => return,
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
    }

    // `aft fix-config` is the configuration migration behind `aft doctor --fix`.
    if invocation.path() == "fix-config" {
        let args = std::env::args_os().skip(2).collect::<Vec<_>>();
        std::process::exit(cli::fix_config::run(args));
    }
    // `aft backups purge` removes undo backups early. It runs before logging
    // and the application start: it either hands the purge to the running
    // daemon or performs it once and exits.
    if invocation.path() == "backups purge" {
        let args = std::env::args_os().skip(2).collect::<Vec<_>>();
        match cli::backups::run(args) {
            Ok(()) => return,
            Err(error) => {
                if !error.report_printed() {
                    invocation.report_error(&error, error.exit_code() == 2);
                }
                std::process::exit(error.exit_code());
            }
        }
    }

    // Cache maintenance runs before logging and the application start.
    if invocation.path() == "cache" || invocation.path().starts_with("cache ") {
        let argv: Vec<std::ffi::OsString> = std::env::args_os().collect();
        std::process::exit(run_cache_command(invocation.path(), argv));
    }

    // Keep the lease outside every context and module-loop lifetime. It is
    // acquired before any cache can be prepared and remains held until process
    // exit; process::exit releases its kernel handle even when Rust skips Drop.
    startup_phase("storage_lease_start");
    let _process_storage_lease = hold_process_storage_lease(&invocation);
    startup_phase("storage_lease_done");

    // Only the daemon's fixed deployment path can be replaced while it runs.
    // Standalone hosts use versioned paths and need no persistent image copy.
    // Pin before PATH discovery or application startup can launch children.
    if subc_connection_file.is_some() {
        startup_phase("executable_pin_start");
        if let Err(error) = aft::pinned_executable::initialize() {
            aft::logging::write_stderr_diagnostic(
                log::Level::Error,
                &format!("cannot pin the running AFT executable: {error}"),
            );
            std::process::exit(1);
        }
        startup_phase("executable_pin_done");
    }

    // Daemon launches can miss user shell PATH entries. Initialize before any
    // AFT threads or executors start so all subprocesses inherit one PATH.
    startup_phase("path_start");
    if matches!(invocation.path(), "" | "--subc") {
        aft::effective_path::initialize_process_path();
    } else {
        aft::effective_path::initialize_cli_path();
    }
    #[cfg(windows)]
    let _ = aft::sandbox_spawn::windows_mxc::support();
    startup_phase("path_done");

    // A server process may itself have been spawned from a governed agent
    // shell (nested daemons in tests and tooling). Shed inherited governance
    // markers before threads start so children reflect THIS process's gates,
    // not an outer daemon's. The gh-shim entry point above runs first and
    // keeps its legitimate read of these markers.
    aft::agent_child_env::scrub_inherited_process_markers();

    // Enable background purging at runtime rather than as an allocator build
    // default: short-lived helpers do not need to start a purge thread.
    #[cfg(target_os = "linux")]
    if invocation.path().is_empty() || subc_connection_file.is_some() {
        enable_server_allocator_background_threads();
    }

    // Environment capture and scrubbing must precede worker creation, while
    // the named global pool must precede context construction and index work.
    startup_phase("rayon_start");
    initialize_global_rayon_pool();
    startup_phase("rayon_done");

    startup_phase("logging_start");
    // A JSON profile report must not have a human log line in front of it.
    if !invocation.json() {
        if uses_subc_stderr(Some(invocation.path()), subc_connection_file.is_some()) {
            aft::logging::init_subc();
        } else {
            aft::logging::init();
        }
        aft::effective_path::log_startup_probe_result();
        aft::pinned_executable::log_startup_notes();
    }
    startup_phase("logging_done");
    aft_base::system_proxy::prime();

    if invocation.path() == "profile" {
        // Dispatched on every platform: `--memory` reads the daemon's census and
        // has no OS dependency, and profile::run itself refuses CPU sampling
        // where it is unsupported. A cfg gate here hid the memory view on
        // Windows behind the sampler's refusal.
        let args = std::env::args_os().skip(2).collect::<Vec<_>>();
        match cli::profile::run(args) {
            Ok(()) => return,
            Err(error) => {
                invocation.report_error(&error, error.exit_code() == 2);
                std::process::exit(error.exit_code());
            }
        }
    }

    if invocation.path() == "warmup" {
        let args = std::env::args_os().skip(2).collect::<Vec<_>>();
        return run_ort_capable_command(|| match cli::warmup::run(args) {
            Ok(()) => 0,
            Err(error) => {
                invocation.report_error(&error, error.exit_code() == 2);
                error.exit_code()
            }
        });
    }

    // Writes the large allocations and bursts the global allocator records;
    // until it runs they wait in a fixed queue.
    aft::alloc_trace::start_logger();

    // subc daemon attach: `aft --subc <connection-file>` swaps the
    // standalone NDJSON-over-stdin transport for the subc module connection.
    // Presence of --subc => subc mode; absence => standalone (the dormancy gate).
    // Fail-loud on connect/auth failure — never silently downgrade to standalone
    // (split-brain index state).
    if let Some(connection_file) = subc_connection_file {
        tracing::info!(pid = std::process::id(), "AFT started in subc mode");
        aft::launch_nonce::log_capture_outcome();
        // The supervised module holds the secret it authenticates to the
        // daemon with, so it loads only an ONNX Runtime it could hash first
        // (see ort_pin), never one found by bare name on the loader search path.
        startup_phase("ort_pin_start");
        aft_index::ort_pin::require_pinned_onnx_runtime();
        startup_phase("ort_pin_done");
        // A single AppContext serves the attached routes (N=1); subc tool calls
        // are routed through the per-actor executor once the first route binds.
        startup_phase("context_start");
        aft::commands::configure::register_runtime_hooks();
        aft::commands::register_shell_handlers();
        aft::subc::register_tool_callbacks();
        let app = App::for_daemon();
        let ctx = Arc::new(AppContext::from_app(Arc::clone(&app), Config::default()));
        startup_phase("context_done");
        let executor = Arc::new(aft::context::Executor::new());
        install_subc_signal_handler(
            Arc::clone(&executor),
            Arc::clone(&ctx),
            app.lsp_child_registry(),
        );
        // Nothing is known yet about settings approval, so leave the user's
        // settings file as it is until the service has said that it is off.
        aft_base::settings_approval::expect_service();
        // Keep the selected user file for the lifetime of the module, including
        // local reads when a service cannot supply its settings.
        let user_config_path = aft::subc_config::startup_module_user_config_path();
        // AFT_TEST_HOLD_ORT_SECTION holds an ORT section open during shutdown,
        // without loading ORT or relying on inference speed. Release builds
        // ignore the environment variable.
        #[cfg(debug_assertions)]
        let _held_ort =
            std::env::var_os("AFT_TEST_HOLD_ORT_SECTION").and_then(|_| aft::ort_lifecycle::enter());
        startup_phase("module_runtime_start");
        match aft::subc::run_subc_mode_with_registration(
            &connection_file,
            ctx,
            executor,
            dispatch,
            user_config_path,
            registration,
        ) {
            Ok(()) => {
                tracing::info!("subc module stopped at the daemon's request; exiting 0");
                // ORT work persists nothing needed by the next module. Close the
                // ORT work gate without waiting and skip native teardown if work
                // is active: waiting would only spend the restart budget.
                aft::slog_info!(
                    "subc exit phase=ort_quiesce active={} budget_ms=0 elapsed_ms={}",
                    aft::ort_lifecycle::active_sections(),
                    aft::subc::exit_elapsed().as_millis()
                );
                let native_idle = aft::ort_lifecycle::close_and_wait(Duration::ZERO);
                aft::slog_info!(
                    "subc exit phase=ort_done native_idle={} elapsed_ms={}",
                    native_idle,
                    aft::subc::exit_elapsed().as_millis()
                );
                let flush_wait = aft::subc::exit_log_flush_wait();
                aft::slog_info!(
                    "subc exit phase=log_flush budget_ms={} elapsed_ms={}",
                    flush_wait.as_millis(),
                    aft::subc::exit_elapsed().as_millis()
                );
                let flushed = aft::logging::flush_durable_log(flush_wait);
                // AFT_TEST_STDERR_EXIT_HOLD keeps every stderr line from here
                // on queued until the stderr exit fence below starts, so a test
                // can prove the fence delivers them rather than rely on the
                // mirror thread happening to run first. Release builds ignore it.
                #[cfg(debug_assertions)]
                if std::env::var_os("AFT_TEST_STDERR_EXIT_HOLD").is_some() {
                    aft::logging::hold_stderr_mirror_until_exit_fence();
                }
                aft::slog_info!(
                    "subc exit phase=log_flush_done flushed={} elapsed_ms={}",
                    flushed,
                    aft::subc::exit_elapsed().as_millis()
                );
                // A bounded queue flush can expire on a slow writer. Take its
                // sink and persist the terminal marker directly so later writes
                // cannot rotate it away before either kind of process exit.
                let terminal = format!(
                    "subc exit phase=process_exit mode={} elapsed_ms={}",
                    if native_idle {
                        "return"
                    } else {
                        "skip_native_teardown"
                    },
                    aft::subc::exit_elapsed().as_millis()
                );
                if let Err(error) = aft::logging::write_terminal_log_sync(&terminal) {
                    aft::logging::write_stderr_diagnostic(
                        log::Level::Error,
                        &format!("terminal log persistence failed: {error}; {terminal}"),
                    );
                }
                #[cfg(debug_assertions)]
                storage_lease_exit_probe();
                // The stderr mirror has its own queue: a durable-file flush does
                // not deliver the shutdown reason to redirected module stderr.
                aft::logging::flush_stderr_on_exit(aft::subc::exit_log_flush_wait());
                aft::pinned_executable::cleanup_at_exit();
                if !native_idle {
                    aft::ort_lifecycle::exit_without_native_teardown(0);
                }
                return;
            }
            // A lost connection is a restart request, not a failure to attach:
            // the supervisor respawns any non-zero exit, and a distinct code keeps
            // it separate from attach/auth failures in the supervisor's ledger.
            Err(aft::subc::SubcError::ConnectionLost) => {
                tracing::error!(
                    code = "connection_lost",
                    "subc connection lost after attach; exiting for supervisor restart"
                );
                aft::ort_lifecycle::exit_process(exit_after_log_flush(
                    SUBC_CONNECTION_LOST_EXIT_CODE,
                ));
            }
            Err(aft::subc::SubcError::ActorFatal) => {
                tracing::error!(
                    code = "actor_fatal",
                    "executor actor went fatal after attach; exiting for supervisor restart"
                );
                aft::ort_lifecycle::exit_process(exit_after_log_flush(SUBC_ACTOR_FATAL_EXIT_CODE));
            }
            Err(error) => {
                log_subc_attach_failure(&connection_file, &error);
                aft::ort_lifecycle::exit_process(exit_after_log_flush(1));
            }
        }
    }

    tracing::info!(pid = std::process::id(), "standalone bridge started");

    aft::commands::configure::register_runtime_hooks();
    aft::commands::register_shell_handlers();
    aft::subc::register_tool_callbacks();
    let app = App::default_shared();
    let ctx = Arc::new(AppContext::from_app(Arc::clone(&app), Config::default()));
    aft::config_live::reload_file_history(
        &ctx,
        aft::subc_config::startup_cortexkit_user_config_path(),
    );
    // Same catalog as in subc mode, written before the first request.
    aft_engine::engram_catalog::refresh_catalog(&ctx.storage_dir());
    ctx.set_daemonless_query_mode(true);
    ctx.defer_database_retry_at_transport();
    let registry = RuntimeRegistry::standalone(app, ctx);
    // P3-02 slice 2: signal handling aggregates all per-actor
    // background registries; drain/dispatch multi-root routing remains later.
    {
        let bg_registries = signal_bg_registries(&registry);
        let lsp_children = registry.app().lsp_child_registry();
        install_signal_handler(bg_registries, lsp_children);
    }

    // Install bash output-compression closures per actor so each background
    // registry captures its own filter registry and compress flag.
    // Future P5 actor creation at attach must call this for each new actor.
    for runtime in registry.iter() {
        install_bash_compressor(runtime);
    }

    // P3-02: stdout/progress is a process service — N>1 must keep one
    // shared sink so response and push frames do not interleave/corrupt.
    let stdout_writer = registry.current().stdout_writer();
    let shutdown_requested = Arc::new(AtomicBool::new(false));
    let shutdown_from_push = Arc::clone(&shutdown_requested);
    registry
        .current()
        .set_progress_sender(Some(Arc::new(Box::new(move |frame: PushFrame| {
            let Ok(mut writer) = stdout_writer.lock() else {
                tracing::error!("stdout push frame lock poisoned; shutting down bridge");
                shutdown_from_push.store(true, Ordering::SeqCst);
                return;
            };
            write_push_frame_or_request_shutdown(&mut *writer, &frame, &shutdown_from_push);
        }))));

    // Stdin is read by a dedicated thread that forwards lines through a
    // channel. The main thread does recv_timeout so it wakes periodically
    // even when no agent traffic is arriving — that periodic wake runs
    // the drain_* functions so background-build channel events (e.g.
    // SemanticIndexEvent::Ready) get processed and their status_changed
    // push frames emitted. Without the wake, the sidebar can stay stuck
    // on "loading" indefinitely until the next request happens to arrive.
    //
    // A deferred request's worker also wakes this loop through
    // `deferred_wake_rx` once its response is ready, so the response is written
    // straight away. The pending poll interval below is only a fallback for
    // deferred responses whose producers do not send that wake.
    const DRAIN_INTERVAL: Duration = Duration::from_millis(250);
    let pending_poll_interval = standalone_pending_poll_interval();
    let mut pending = PendingResponses::default();
    let mut database_retry: Option<ParkedDatabaseRetry> = None;
    let mut configure_maintenance = aft::runtime_drain::StandaloneConfigureMaintenance::default();
    let mut queued_lines = VecDeque::new();
    let input_budget = InputBudget::new(MAX_RETAINED_BYTES, MAX_RETAINED_ITEMS);
    let reader_budget = Arc::clone(&input_budget);
    let (line_tx, line_rx) = crossbeam_channel::bounded::<InputFrame>(MAX_RETAINED_ITEMS);
    let (deferred_wake_tx, deferred_wake_rx) = crossbeam_channel::bounded::<()>(1);
    // Holding a sender here keeps the wake channel connected for the whole
    // loop even if the process-wide slot was already taken, so waiting on it
    // can never spin on a disconnected receiver.
    let _deferred_wake_keepalive = deferred_wake_tx.clone();
    let _ = DEFERRED_RESPONSE_WAKER.set(deferred_wake_tx);
    let mut graceful_stdin_shutdown = false;
    // While an edit waits on its type checker (see
    // `dispatch_with_offloaded_validation`), `validation_gate` holds that
    // edit's request id. Only `is_served_during_pending_validation` commands
    // are answered meanwhile; everything else is parked in `held_lines`, in
    // arrival order, and replayed ahead of newer input once the edit's response
    // has been written. This keeps file mutations strictly serialized: a second
    // edit of the same file cannot start until the first one has finished.
    let mut validation_gate: Option<String> = None;
    let mut held_lines = HeldInput::new(MAX_HELD_BYTES, MAX_HELD_ITEMS);
    const VALIDATION_GATE_POLL_INTERVAL: Duration = DRAIN_INTERVAL;
    thread::spawn(move || {
        let stdin = io::stdin();
        let mut reader = stdin.lock();
        loop {
            let (result, fatal) =
                match standalone_input::read_bounded_line(&mut reader, MAX_LINE_BYTES) {
                    Ok(Some(line)) => (line.result, false),
                    Ok(None) => break,
                    Err(error) => (Err(error), true),
                };
            let Some(frame) = reader_budget.admit(result) else {
                break;
            };
            if line_tx.send(frame).is_err() || fatal {
                break;
            }
        }
    });

    #[cfg(debug_assertions)]
    if let Some(count) = std::env::var("AFT_TEST_STANDALONE_INITIAL_REQUEST_COUNT")
        .ok()
        .and_then(|raw| raw.parse::<usize>().ok())
    {
        // Queue the fixture's entire initial burst before configure can start
        // maintenance, rather than guessing when the stdin reader is scheduled.
        for _ in 0..count {
            match line_rx.recv() {
                Ok(line) => queued_lines.push_back(line),
                Err(_) => break,
            }
        }
    }

    loop {
        if shutdown_requested.load(Ordering::SeqCst) {
            break;
        }

        if validation_gate
            .as_deref()
            .is_some_and(|request_id| !pending.contains(request_id))
        {
            validation_gate = None;
            while let Some(line) = held_lines.pop_back() {
                queued_lines.push_front(line);
            }
        }
        let gated = validation_gate.is_some();

        let configure_pending = configure_maintenance.has_pending(registry.current());
        let recv_timeout = if gated {
            VALIDATION_GATE_POLL_INTERVAL
        } else if configure_pending {
            Duration::from_millis(100)
        } else if pending.is_empty() {
            DRAIN_INTERVAL
        } else {
            pending_poll_interval
        };
        let mut retry_epoch = None;
        let line_frame = if !gated
            && database_retry
                .as_ref()
                .is_some_and(|retry| retry.ready(registry.current()))
        {
            let retry = database_retry.take().unwrap();
            retry_epoch = Some(retry.epoch);
            retry.frame
        } else if let Some(result) = queued_lines.pop_front() {
            result
        } else {
            match wait_for_loop_input(&line_rx, &deferred_wake_rx, recv_timeout) {
                LoopInput::Line(result) => result,
                LoopInput::DeferredResponseReady => {
                    // A deferred worker finished: write its response now
                    // instead of at the next poll. Runtime drains keep their
                    // own schedule (the timeout branches below).
                    if let Err(e) = write_ready_pending(registry.current(), &mut pending) {
                        tracing::error!(code = ?e.kind(), error = %e, "writing to stdout failed");
                        break;
                    }
                    continue;
                }
                LoopInput::Timeout if gated => {
                    // Runtime drains stay paused while the edit finishes,
                    // exactly as they were while an edit ran inline; only the
                    // edit's own deferred response is polled.
                    if let Err(e) = write_ready_pending(registry.current(), &mut pending) {
                        tracing::error!(code = ?e.kind(), error = %e, "writing to stdout failed");
                        break;
                    }
                    continue;
                }
                LoopInput::Disconnected if gated => {
                    // Stdin closed with requests still held behind the edit:
                    // finish the edit and replay them before shutting down.
                    let _ = deferred_wake_rx.recv_timeout(VALIDATION_GATE_POLL_INTERVAL);
                    if let Err(e) = write_ready_pending(registry.current(), &mut pending) {
                        tracing::error!(code = ?e.kind(), error = %e, "writing to stdout failed");
                        break;
                    }
                    continue;
                }
                LoopInput::Timeout => {
                    // Periodic drain so push frames flow even without requests.
                    // The request-critical configure prefix runs before a cooperative
                    // suffix step; storage-wide sweeps run on separate threads.
                    let mut collect_queued = || collect_queued_lines(&line_rx, &mut queued_lines);
                    if let Err(e) = drain_runtime_events_and_write_pending_cooperatively(
                        &registry,
                        &mut pending,
                        &mut configure_maintenance,
                        &mut collect_queued,
                    ) {
                        tracing::error!(code = ?e.kind(), error = %e, "writing to stdout failed");
                        break;
                    }
                    #[cfg(any(target_os = "macos", target_os = "linux"))]
                    {
                        let now = std::time::Instant::now();
                        let _ = aft::memory::spawn_allocator_slack_relief_if_due(now);
                    }
                    if shutdown_requested.load(Ordering::SeqCst) {
                        break;
                    }
                    continue;
                }
                LoopInput::Disconnected => {
                    // Human-readable reason line; the phase markers below cover the
                    // shutdown sequence itself. protocol_test asserts this banner.
                    tracing::info!("stdin closed, shutting down");
                    graceful_stdin_shutdown = true;
                    break;
                }
            }
        };

        let line = match &line_frame.result {
            Ok(l) => l,
            Err(e) => {
                if let Some(response) = recoverable_stdin_error(e) {
                    if let Err(error) = write_response(registry.current(), &response) {
                        tracing::error!(code = ?error.kind(), error = %error, "writing to stdout failed");
                        break;
                    }
                    continue;
                }
                tracing::error!(code = ?e.kind(), error = %e, "reading from stdin failed");
                break;
            }
        };

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let mut shutdown_after_response = false;
        let mut progress_request_id = None;
        let response = match parse_transport_request(trimmed) {
            Ok((req, handles_progress)) => {
                if database_retry
                    .as_ref()
                    .is_some_and(|retry| retry.id == req.id)
                {
                    Some(duplicate_request_response(&req.id))
                } else if let Some(response) = duplicate_pending_response(&req, &pending) {
                    Some(response)
                } else if retry_epoch
                    .is_some_and(|epoch| epoch != registry.current().database_open_epoch())
                {
                    Some(AppContext::database_initializing_refusal(&req.id))
                } else if req.command == "cancel_request"
                    && database_retry
                        .as_ref()
                        .is_some_and(|retry| cancel_request_target(&req) == Some(retry.id.as_str()))
                {
                    let terminal = database_retry.take().unwrap().cancelled();
                    if let Err(error) = write_response(registry.current(), &terminal) {
                        tracing::error!(code = ?error.kind(), error = %error, "writing to stdout failed");
                        break;
                    }
                    Some(Response::success(
                        &req.id,
                        serde_json::json!({
                            "cancelled": true,
                            "request_id": terminal.id,
                        }),
                    ))
                } else {
                    if gated && !is_served_during_pending_validation(&req.command) {
                        if let Err(_refused) = held_lines.push(line_frame) {
                            if let Err(error) = write_response(
                                registry.current(),
                                &input_queue_full_response(&req.id),
                            ) {
                                tracing::error!(code = ?error.kind(), error = %error, "writing to stdout failed");
                                break;
                            }
                        }
                        continue;
                    }
                    if !gated {
                        // The first request after each configure waits for the request-critical
                        // prefix. The remaining project-runtime and indexing work stays
                        // cooperative, so even ping runs before another suffix unit.
                        configure_maintenance.drain_prefix(registry.current());
                        if configure_maintenance.has_pending(registry.current()) {
                            aft::runtime_drain::note_configure_maintenance_yield(
                                queued_lines.len() + 1,
                            );
                        }
                        // Install any completed search index before applying watcher changes.
                        // These bounded, non-blocking drains let each request use the freshest
                        // available index without waiting for configure maintenance.
                        aft::logging::note_drain_slice();
                        drain_non_configure_runtime_events(&registry);
                    }
                    let request_id = req.id.clone();
                    let session_id = req.session().to_string();
                    let command = req.command.clone();
                    let attach_command = attach_command_for_request(&req);
                    // Standalone requests share one selected runtime. The envelope
                    // has no separate root selector, so do not infer a runtime from
                    // a file path inside an individual tool's arguments.
                    let runtime = registry.current();
                    let log_session = standalone_log_session(&req, runtime);
                    if retry_epoch.is_none()
                        && database_retry.is_none()
                        && runtime.claim_database_runtime_retry(
                            tool_call_name(&req).unwrap_or(&req.command),
                        )
                    {
                        database_retry =
                            Some(ParkedDatabaseRetry::start(&req, line_frame, runtime));
                        continue;
                    }
                    if handles_progress {
                        runtime.record_request_handles_progress(&request_id);
                    }
                    progress_request_id = Some(request_id.clone());
                    runtime.note_request();
                    // Keep the request's configuration snapshot pinned through
                    // standalone response finalization.
                    let _request_pin = runtime.pin_config();
                    let dispatch_result = catch_unwind(AssertUnwindSafe(|| {
                        log_ctx::with_context(log_session, || {
                            dispatch_with_pending_admission(req, runtime, &mut pending)
                        })
                    }));
                    match dispatch_result {
                        Ok(DispatchOutcome::Immediate(mut response)) => {
                            aft::response_finalize::finalize_response(
                                &mut response,
                                runtime,
                                &session_id,
                                &attach_command,
                            );
                            Some(response)
                        }
                        Ok(DispatchOutcome::Deferred(pending_response)) => {
                            let gates_on_validation = pending_response.holds_validation_barrier();
                            match pending
                                .register(pending_response.with_admitted_config(runtime.config()))
                            {
                                Ok(()) => {
                                    if gates_on_validation {
                                        validation_gate = Some(request_id.clone());
                                    }
                                    None
                                }
                                Err(rejected) => {
                                    if let Some(cancellation) = rejected.cancellation {
                                        cancellation.request_cancel();
                                    }
                                    Some(duplicate_request_response(&request_id))
                                }
                            }
                        }
                        Err(payload) => {
                            shutdown_after_response = true;
                            Some(dispatch_panic_response(
                                request_id,
                                &command,
                                payload.as_ref(),
                            ))
                        }
                    }
                }
            }
            Err(e) => {
                // Never log the raw line: a malformed request can still carry
                // bash command text, file contents for write/edit, or search
                // queries. Length and a short hash are enough to correlate it
                // with a copy the client kept. The parser error itself is
                // bounded because serde can quote a mistyped value in it.
                let error_text = aft::log_redact::aft_redactor(&e.to_string()).into_owned();
                tracing::error!(
                    code = "parse_error",
                    error = %aft::log_redact::truncate_for_log(&error_text, PARSE_ERROR_LOG_BYTES),
                    input_summary = %aft::log_redact::unlogged_input_summary(trimmed),
                    "bridge refused a malformed request"
                );
                Some(Response::error(
                    parse_error_request_id(trimmed),
                    "parse_error",
                    format!("failed to parse request: {}", e),
                ))
            }
        };

        if let Some(response) = response {
            let result = write_response(registry.current(), &response);
            if let Some(request_id) = progress_request_id {
                registry
                    .current()
                    .clear_request_handles_progress(&request_id);
            }
            if let Err(e) = result {
                tracing::error!(code = ?e.kind(), error = %e, "writing to stdout failed");
                break;
            }
        }
        let gated = validation_gate.is_some();
        if !gated {
            drain_configure_warning_events_for_registry(&registry);
        }
        if let Err(e) = write_ready_pending(registry.current(), &mut pending) {
            tracing::error!(code = ?e.kind(), error = %e, "writing to stdout failed");
            break;
        }
        if shutdown_after_response || shutdown_requested.load(Ordering::SeqCst) {
            break;
        }
        if gated {
            // Background work resumes once the edit's response is written.
            continue;
        }

        // One suffix unit per served request, whether or not more requests are
        // queued. Yielding only on idle gaps starves the suffix under a steady
        // request stream: an agent polling right after configure never left
        // the 100 ms silence the idle branch waits for, so the project watcher
        // (a suffix unit) never started and ignore-rule changes went unseen.
        // Units are bounded by construction, and the cost lands after the
        // response is written, so the served request's latency is unchanged.
        if configure_maintenance.has_pending(registry.current()) {
            configure_maintenance.drain_one(registry.current());
        }
        let queued = collect_queued_lines(&line_rx, &mut queued_lines);
        if queued > 0 {
            if configure_maintenance.has_pending(registry.current()) {
                aft::runtime_drain::note_configure_maintenance_yield(queued);
            }
        } else {
            drain_non_configure_runtime_events(&registry);
        }
    }

    input_budget.close();
    let shutdown_started = Instant::now();
    aft::slog_info!(
        "shutdown phase=begin graceful_stdin={}",
        graceful_stdin_shutdown
    );
    if let Some(retry) = database_retry {
        if let Err(error) = write_response(registry.current(), &retry.cancelled()) {
            tracing::error!(code = ?error.kind(), error = %error, "writing a shutdown response to stdout failed");
        }
    }
    pending.drain_on_shutdown_delivering(registry.current(), |mut resolved| {
        aft::response_finalize::finalize_response(
            &mut resolved.response,
            registry.current(),
            &resolved.session_id,
            &resolved.attach_command,
        );
        if let Err(error) = write_response(registry.current(), &resolved.response) {
            tracing::error!(code = ?error.kind(), error = %error, "writing a shutdown response to stdout failed");
        }
        registry
            .current()
            .clear_request_handles_progress(&resolved.response.id);
    });
    aft::slog_info!("shutdown phase=pending_responses_drained");
    aft::slog_info!("shutdown phase=runtime_cleanup_start");
    let mut clients = Vec::new();
    for runtime in registry.iter() {
        runtime.provisional_identity_retry().shutdown();
        clients.extend(runtime.lsp().take_all_clients());
        runtime.bash_background().detach();
    }
    aft::lsp::manager::LspManager::shutdown_at_process_exit(
        clients,
        registry.app().lsp_child_registry(),
    );
    aft::slog_info!("shutdown phase=runtime_cleanup_done");
    aft::slog_info!(
        "shutdown phase=complete elapsed_ms={}",
        shutdown_started.elapsed().as_millis()
    );
    aft::logging::flush_durable_log(DURABLE_LOG_EXIT_FLUSH);
    // A detached semantic worker may still be inside ONNX Runtime (creating its
    // environment, loading the model, or embedding). Returning from main would
    // run ORT's C++ static destructors underneath it and crash at exit, so wait
    // for that native work to finish, or skip native teardown if it will not.
    aft::ort_lifecycle::quiesce_before_return(0);
}

#[cfg(test)]
fn drain_runtime_events(registry: &RuntimeRegistry) {
    for runtime in registry.iter() {
        aft::runtime_drain::drain_deferred_configure_maintenance(runtime);
        aft::runtime_drain::drain_configure_warning_events(runtime);
        aft::config_live::drain_config_reload(runtime);
        aft::runtime_drain::drain_inspect_events(runtime);
        aft::runtime_drain::drain_watcher_events(runtime);
        aft::runtime_drain::drain_lsp_events(runtime);
        aft::runtime_drain::shutdown_idle_lsp(runtime);
    }
    aft::logging::perf_tick::<AppContext>(None);
}

fn drain_runtime_events_cooperatively(
    registry: &RuntimeRegistry,
    configure: &mut aft::runtime_drain::StandaloneConfigureMaintenance,
    queued_requests: &mut impl FnMut() -> usize,
) {
    // Standalone mode keeps this progress state with its runtime so deferred
    // configure work resumes at the next step.
    let runtime = registry.current();
    if configure.has_pending(runtime) {
        configure.drain_prefix(runtime);
        let has_more = configure.has_pending(runtime) && configure.drain_one(runtime);
        let queued = queued_requests();
        if queued > 0 && has_more {
            aft::runtime_drain::note_configure_maintenance_yield(queued);
        }
        if has_more || queued > 0 {
            return;
        }
    }

    drain_non_configure_runtime_events(registry);
}

fn drain_non_configure_runtime_events(registry: &RuntimeRegistry) {
    let runtime = registry.current();
    aft::runtime_drain::follow_configure_with_data_layer(runtime);
    // Advance build channels before watcher deltas, then diagnostics.
    aft::runtime_drain::drain_configure_warning_events(runtime);
    aft::config_live::drain_config_reload(runtime);
    aft::runtime_drain::drain_inspect_events(runtime);
    aft::runtime_drain::drain_watcher_events(runtime);
    aft::runtime_drain::drain_on_demand_callgraph_build(runtime);
    aft::runtime_drain::drain_lsp_events(runtime);
    aft::runtime_drain::shutdown_idle_lsp(runtime);
    aft::logging::perf_tick::<AppContext>(None);
    aft::runtime_drain::spawn_standalone_log_maintenance();
    let maintenance_db = runtime.database_for_background_observation();
    aft::db::write_ledger::maybe_spawn_fold(maintenance_db.clone());
    aft::stale_storage::maybe_spawn(maintenance_db.clone(), || Some(vec![runtime.config()]));
    aft::bash_background::persistence::retention::maybe_spawn_retention(maintenance_db, || {
        Some(signal_bg_registries(registry))
    });
}

/// Default interval at which the standalone loop polls deferred responses that
/// did not wake it.
const PENDING_POLL_INTERVAL: Duration = Duration::from_millis(100);

fn standalone_pending_poll_interval() -> Duration {
    // Test seam: stretching the fallback poll lets a test prove that a deferred
    // response is written because its worker woke the loop, not because the
    // poll came round.
    std::env::var("AFT_TEST_PENDING_POLL_INTERVAL_MS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(PENDING_POLL_INTERVAL)
}

/// Wakes the standalone loop when a deferred worker has its response ready.
/// It is set only by the standalone loop; elsewhere (the subc daemon, unit
/// tests) waking is a no-op and those callers poll as before.
static DEFERRED_RESPONSE_WAKER: std::sync::OnceLock<crossbeam_channel::Sender<()>> =
    std::sync::OnceLock::new();

fn wake_standalone_loop_for_deferred_response() {
    if let Some(waker) = DEFERRED_RESPONSE_WAKER.get() {
        // A full slot already holds an unread wake, and one wake makes the
        // loop poll every pending response, so dropping this one loses nothing.
        let _ = waker.try_send(());
    }
}

/// What the standalone loop woke up for.
enum LoopInput {
    /// A line read from stdin.
    Line(InputFrame),
    /// A deferred worker finished and its response can be written.
    DeferredResponseReady,
    /// Nothing arrived within the wait; time for periodic work.
    Timeout,
    /// Stdin closed and every line it produced has been received.
    Disconnected,
}

fn wait_for_loop_input(
    line_rx: &crossbeam_channel::Receiver<InputFrame>,
    deferred_wake_rx: &crossbeam_channel::Receiver<()>,
    timeout: Duration,
) -> LoopInput {
    crossbeam_channel::select! {
        recv(line_rx) -> line => match line {
            Ok(line) => LoopInput::Line(line),
            Err(_) => LoopInput::Disconnected,
        },
        recv(deferred_wake_rx) -> _ => LoopInput::DeferredResponseReady,
        default(timeout) => LoopInput::Timeout,
    }
}

fn collect_queued_lines(
    line_rx: &crossbeam_channel::Receiver<InputFrame>,
    queued_lines: &mut VecDeque<InputFrame>,
) -> usize {
    while let Ok(line) = line_rx.try_recv() {
        queued_lines.push_back(line);
    }
    queued_lines.len()
}

fn drain_runtime_events_and_write_pending_cooperatively(
    registry: &RuntimeRegistry,
    pending: &mut PendingResponses,
    configure: &mut aft::runtime_drain::StandaloneConfigureMaintenance,
    queued_requests: &mut impl FnMut() -> usize,
) -> io::Result<usize> {
    let ctx = registry.current();
    let mut written = write_ready_pending(ctx, pending)?;
    drain_runtime_events_cooperatively(registry, configure, queued_requests);
    written += write_ready_pending(ctx, pending)?;
    Ok(written)
}

fn write_ready_pending(ctx: &AppContext, pending: &mut PendingResponses) -> io::Result<usize> {
    finalize_ready_pending(ctx, pending, |response| write_response(ctx, response))
}

#[cfg(test)]
fn drain_runtime_events_and_write_pending_to_writer(
    registry: &RuntimeRegistry,
    pending: &mut PendingResponses,
    writer: &mut impl Write,
) -> io::Result<usize> {
    let ctx = registry.current();
    let mut written = write_ready_pending_to_writer(ctx, pending, writer)?;
    drain_runtime_events(registry);
    written += write_ready_pending_to_writer(ctx, pending, writer)?;
    Ok(written)
}

#[cfg(test)]
fn write_ready_pending_to_writer(
    ctx: &AppContext,
    pending: &mut PendingResponses,
    writer: &mut impl Write,
) -> io::Result<usize> {
    finalize_ready_pending(ctx, pending, |response| {
        write_response_to_writer(writer, response)
    })
}

fn finalize_ready_pending(
    ctx: &AppContext,
    pending: &mut PendingResponses,
    mut write: impl FnMut(&Response) -> io::Result<()>,
) -> io::Result<usize> {
    pending.poll_ready_with(ctx, |mut resolved| {
        aft::response_finalize::finalize_response(
            &mut resolved.response,
            ctx,
            &resolved.session_id,
            &resolved.attach_command,
        );
        let result = write(&resolved.response);
        ctx.clear_request_handles_progress(&resolved.response.id);
        result
    })
}

fn drain_configure_warning_events_for_registry(registry: &RuntimeRegistry) {
    for runtime in registry.iter() {
        aft::runtime_drain::drain_configure_warning_events(runtime);
    }
}

fn signal_bg_registries(registry: &RuntimeRegistry) -> Vec<BgTaskRegistry> {
    registry
        .iter()
        .map(|runtime| runtime.bash_background().clone())
        .collect()
}

fn install_bash_compressor(runtime: &AppContext) {
    // Install bash output-compression closure on the BgTaskRegistry. The
    // closure captures the shared filter-registry handle and the shared
    // compress-flag (atomic) so the watchdog thread can compress without
    // touching the rest of AppContext. The flag is updated from `configure`
    // when `experimental.bash.compress` changes; the filter registry is
    // updated when `reset_filter_registry` is called.
    let filter_registry_handle = runtime.shared_filter_registry();
    let compress_flag = runtime.bash_compress_flag();
    runtime.bash_background().set_compressor_with_exit_code(
        move |command: &str, output: String, exit_code: Option<i64>| {
            if !compress_flag.load(std::sync::atomic::Ordering::Relaxed) {
                return aft_compress::compress::CompressionResult::new(output);
            }
            let registry_guard = match filter_registry_handle.read() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            aft_compress::compress::compress_with_registry_exit_code(
                command,
                &output,
                exit_code,
                &registry_guard,
            )
        },
    );
}

#[cfg(unix)]
fn install_signal_handler(bg_registries: Vec<BgTaskRegistry>, lsp_children: LspChildRegistry) {
    let signals = signal_hook::iterator::Signals::new([
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGTERM,
    ]);
    let Ok(mut signals) = signals else {
        if let Err(error) = signals {
            tracing::error!(code = ?error.kind(), error = %error, "failed to install signal handlers");
        }
        return;
    };

    std::thread::spawn(move || {
        if let Some(signal) = signals.forever().next() {
            // Plugin restarts can SIGTERM the bridge while background bash jobs
            // are still running. Detach first so child handles are not killed by
            // Rust drop glue and can be rehydrated from disk.
            for registry in &bg_registries {
                registry.detach();
            }
            // Kill LSP children synchronously before exit. Without this, LSP
            // child processes (typescript-language-server, biome lsp-proxy,
            // etc.) get orphaned to PID 1 because process::exit bypasses the
            // graceful shutdown path that LspManager::shutdown_all uses on
            // the natural stdin-closed exit. Graceful shutdown takes up to
            // 5s per server (shutdown request + exit notification + poll),
            // which is too slow for a signal handler — we SIGKILL instead.
            let killed = lsp_children.kill_all();
            if killed > 0 {
                aft::slog_info!("signal {}: killed {} LSP child process(es)", signal, killed);
            }
            aft::ort_lifecycle::exit_process(exit_after_log_flush(128 + signal));
        }
    });
}

#[cfg(unix)]
fn install_subc_signal_handler(
    executor: Arc<aft::context::Executor>,
    initial_ctx: Arc<AppContext>,
    lsp_children: LspChildRegistry,
) {
    let signals = signal_hook::iterator::Signals::new([
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGTERM,
    ]);
    let Ok(mut signals) = signals else {
        if let Err(error) = signals {
            tracing::error!(code = ?error.kind(), error = %error, "failed to install subc signal handlers");
        }
        return;
    };

    std::thread::spawn(move || {
        if let Some(signal) = signals.forever().next() {
            // When this process is shutting down during a subc drain, it may
            // receive SIGTERM before the async cleanup code runs. Detach each
            // live actor's background registry now so any running bash
            // subprocesses keep their task metadata and can be recovered after
            // the process restarts.
            let mut contexts = executor.actor_contexts();
            if !contexts.iter().any(|ctx| Arc::ptr_eq(ctx, &initial_ctx)) {
                contexts.push(Arc::clone(&initial_ctx));
            }
            for actor_ctx in &contexts {
                actor_ctx.bash_background().detach();
            }
            let killed = lsp_children.kill_all();
            if killed > 0 {
                aft::slog_info!(
                    "subc signal {}: killed {} LSP child process(es)",
                    signal,
                    killed
                );
            }
            aft::ort_lifecycle::exit_process(exit_after_log_flush(128 + signal));
        }
    });
}

#[cfg(not(unix))]
fn install_subc_signal_handler(
    _executor: Arc<aft::context::Executor>,
    initial_ctx: Arc<AppContext>,
    lsp_children: LspChildRegistry,
) {
    install_signal_handler(vec![initial_ctx.bash_background().clone()], lsp_children);
}

#[cfg(not(unix))]
static WINDOWS_SIGNAL_REGISTRIES: std::sync::OnceLock<(Vec<BgTaskRegistry>, LspChildRegistry)> =
    std::sync::OnceLock::new();

#[cfg(windows)]
unsafe extern "system" fn windows_console_handler(ctrl_type: u32) -> i32 {
    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;
    const CTRL_CLOSE_EVENT: u32 = 2;
    const CTRL_LOGOFF_EVENT: u32 = 5;
    const CTRL_SHUTDOWN_EVENT: u32 = 6;

    if matches!(
        ctrl_type,
        CTRL_C_EVENT
            | CTRL_BREAK_EVENT
            | CTRL_CLOSE_EVENT
            | CTRL_LOGOFF_EVENT
            | CTRL_SHUTDOWN_EVENT
    ) {
        if let Some((bg_registries, lsp_children)) = WINDOWS_SIGNAL_REGISTRIES.get() {
            for registry in bg_registries {
                registry.detach();
            }
            let killed = lsp_children.kill_all();
            if killed > 0 {
                aft::slog_info!(
                    "windows console event {ctrl_type}: killed {killed} LSP child process(es)"
                );
            }
        }
        1
    } else {
        0
    }
}

#[cfg(windows)]
#[link(name = "Kernel32")]
unsafe extern "system" {
    fn SetConsoleCtrlHandler(
        handler: Option<unsafe extern "system" fn(u32) -> i32>,
        add: i32,
    ) -> i32;
}

#[cfg(not(unix))]
fn install_signal_handler(bg_registries: Vec<BgTaskRegistry>, lsp_children: LspChildRegistry) {
    #[cfg(windows)]
    {
        let _ = WINDOWS_SIGNAL_REGISTRIES.set((bg_registries, lsp_children));
        // SAFETY: registers a process-global console-control callback. The
        // callback only uses cloneable registries stored in OnceLock.
        let ok = unsafe { SetConsoleCtrlHandler(Some(windows_console_handler), 1) };
        if ok == 0 {
            tracing::error!("failed to install Windows console control handler");
        }
    }

    #[cfg(not(windows))]
    {
        let _ = (bg_registries, lsp_children);
    }
}

fn log_subc_attach_failure(connection_file: &std::path::Path, error: &aft::subc::SubcError) {
    tracing::error!(
        code = error.code(),
        path = %connection_file.display(),
        error = %error,
        "subc attach failed"
    );
}

fn write_push_frame_or_request_shutdown(
    writer: &mut impl Write,
    frame: &PushFrame,
    shutdown_requested: &AtomicBool,
) {
    if let Err(error) = write_push_frame(writer, frame) {
        tracing::error!(
            code = ?error.kind(),
            error = %error,
            "writing a push frame failed; shutting down the bridge"
        );
        shutdown_requested.store(true, Ordering::SeqCst);
    }
}

fn dispatch_panic_response(
    request_id: impl Into<String>,
    command: &str,
    payload: &(dyn std::any::Any + Send),
) -> Response {
    let panic_message = panic_payload_message(payload);
    tracing::error!(
        command = command,
        error = %panic_message,
        "bridge command panicked; shutting down the bridge"
    );
    Response::error(
        request_id,
        "internal_error",
        format!("command '{command}' panicked: {panic_message}"),
    )
}

fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&'static str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

#[cfg(test)]
thread_local! {
    /// Runs inside `dispatch` after the request pinned its config snapshot.
    static DISPATCH_CONFIG_PROBE: std::cell::RefCell<Option<Box<dyn Fn(&AppContext)>>> =
        const { std::cell::RefCell::new(None) };
    // Transferred to the next deferred worker on this test thread only.
    static DEFERRED_DISPATCH_PROBE: std::cell::RefCell<Option<Box<dyn FnOnce(&AppContext) + Send>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn dispatch_config_probe_for_test(ctx: &AppContext) {
    DISPATCH_CONFIG_PROBE.with(|probe| {
        if let Some(probe) = probe.borrow().as_ref() {
            probe(ctx);
        }
    });
}

fn dispatch(req: RawRequest, ctx: &AppContext) -> Response {
    with_standalone_history(req, ctx, |req| {
        aft::native_route::with_native_route(req, ctx, dispatch_on_route)
    })
}

fn with_standalone_history(
    req: RawRequest,
    ctx: &AppContext,
    run: impl FnOnce(RawRequest) -> Response,
) -> Response {
    use aft::backup::boundary::current_history_admission;
    let (name, params) = standalone_history_inputs(&req);
    if !aft::commands::history_access::uses_history(name, params) {
        return run(req);
    }
    let _config = ctx.pin_config();
    let admission = ctx.admit_local_history(ctx.config().harness.as_ref());
    if let Some(response) = aft::commands::history_access::refusal(admission, name, params, &req.id)
    {
        return response;
    }
    let install = current_history_admission().is_none().then_some(admission);
    run_with_history(install, || run(req))
}

fn standalone_history_inputs(req: &RawRequest) -> (&str, &serde_json::Value) {
    let name = tool_call_name(&req).unwrap_or(&req.command);
    let params = if req.command == "tool_call" {
        req.params
            .get("arguments")
            .or_else(|| req.params.get("args"))
            .unwrap_or(&req.params)
    } else {
        &req.params
    };
    (name, params)
}

fn standalone_offload_history(
    req: &RawRequest,
    ctx: &AppContext,
    config: &Config,
) -> Option<aft::backup::boundary::HistoryAdmission> {
    let (name, params) = standalone_history_inputs(req);
    aft::commands::history_access::uses_history(name, params)
        .then(|| ctx.admit_local_history(config.harness.as_ref()))
}

fn run_with_history<R>(
    admission: Option<aft::backup::boundary::HistoryAdmission>,
    run: impl FnOnce() -> R,
) -> R {
    if let Some(admission) = admission {
        aft::backup::boundary::with_history_admission(admission, run)
    } else {
        run()
    }
}

fn dispatch_on_route(req: RawRequest, ctx: &AppContext) -> Response {
    #[cfg(feature = "test-hooks")]
    {
        conformance_read_gate::wait(&req);
        conformance_custody_gate::enter(&req);
    }
    if req.worker_session() {
        ctx.disable_rust_cargo_for_worker();
    }
    if let Some(response) = ctx.database_runtime_refusal(&req.id, &req.command) {
        return response;
    }
    // Every read of `ctx.config()` in this request sees the snapshot published
    // when it was admitted, so a live config reload switches over between
    // requests, never in the middle of one (path restriction, sandbox).
    let _config_pin = ctx.pin_config();
    #[cfg(test)]
    dispatch_config_probe_for_test(ctx);
    let (watcher_pending, callgraph_pending) =
        aft::response_finalize::query_pending(ctx, &req.command);
    let requester = (req.id.clone(), req.session().to_owned());
    let _finish_undo_steps = (req.command != "configure"
        && !aft::run_tool_call::is_read_only_request(&req))
    .then(|| aft::run_tool_call::FinishUndoSteps(ctx));
    let close_data_walks = matches!(
        req.command.as_str(),
        "grep" | "glob" | "semantic_search" | "outline" | "zoom"
    ) && ctx.config().sandbox.close_cortexkit_data;
    let _read_deny = ctx.read_deny_guard();
    let _shares = ctx.network_share_guard(&req.id);
    let _own_workspace = ctx.own_workspace_guard();
    let _judged = ctx.judged_request_guard();
    let wraps_tool = req.command == "tool_call";
    let mut response =
        aft::context::confinement::with_closed_cortexkit_data(close_data_walks, || {
            // An implicit search root needs the same check as an explicit path.
            if (close_data_walks || aft::context::confinement::read_deny::current().is_some())
                && req.command == "semantic_search"
                && req.params["path"]
                    .as_str()
                    .is_none_or(|path| path.trim().is_empty())
            {
                if let Some(root) = ctx.config().project_root.as_deref() {
                    if let Err(refusal) = aft::context::confinement::check_walk_root(&req.id, root)
                    {
                        return refusal;
                    }
                }
            }
            dispatch_command(req, ctx)
        });
    if !wraps_tool {
        aft::context::confinement::count_denied(&mut response);
    }
    aft::response_finalize::attach_watcher_query_gap(&mut response, watcher_pending);
    aft::response_finalize::attach_request_callgraph_pending_gaps(
        &mut response,
        callgraph_pending.as_ref(),
        ctx,
        &requester.0,
        &requester.1,
    );
    response
}

fn dispatch_command(req: RawRequest, ctx: &AppContext) -> Response {
    aft::commands::tool_call::register_dispatch(dispatch);
    // A parent folder session answers index-backed commands from its child
    // repositories' own indexes (grep and glob fan out inside their handlers).
    if let Some(response) = aft::commands::parent_query::route(&req, ctx) {
        return response;
    }
    match req.command.as_str() {
        "ping" => Response::success(&req.id, serde_json::json!({ "command": "pong" })),
        "version" => Response::success(
            &req.id,
            serde_json::json!({ "version": env!("CARGO_PKG_VERSION") }),
        ),
        "echo" => handle_echo(&req),
        "tool_call" => aft::commands::tool_call::handle(&req, ctx),
        // Registration never depends on runtime gates, so a registered bash
        // tool or companion reports the gate instead of disappearing.
        "bash" | "powershell" | "bash_status" | "bash_kill" | "bash_write"
            if !ctx.config().bash.enabled =>
        {
            Response::error(
                &req.id,
                "bash_disabled",
            "Shell execution is disabled. Use another available tool or ask the person to enable shell execution.",
            )
        }
        "inspect" if !ctx.config().inspect.enabled => Response::error(
            &req.id,
            "inspect_disabled",
            "Inspection is disabled. Use another available check or ask the person to enable inspection.",
        ),
        "bash" | "powershell" => aft::commands::bash::handle(&req, ctx),
        "bash_abort_inflight" => aft::commands::bash_abort_inflight::handle(&req, ctx),
        "bash_artifact_owned" => aft::commands::bash_artifact_owned::handle(&req, ctx),
        "outside_grant_covers" => aft::commands::outside_grant_covers::handle(&req, ctx),
        "bash_owned_tasks" => aft::commands::bash_owned_tasks::handle(&req, ctx),
        "bash_wake_sessions" => aft::commands::bash_wake_sessions::handle(&req, ctx),
        "bash_drain_completions" => aft::commands::bash_drain_completions::handle(&req, ctx),
        "bash_ack_completions" => aft::commands::bash_drain_completions::handle_ack(&req, ctx),
        "bash_status" => aft::commands::bash_status::handle(&req, ctx),
        "bash_notify" => aft::commands::bash_notify::handle(&req, ctx),
        "bash_unnotify" => aft::commands::bash_notify::handle_unnotify(&req, ctx),
        "bash_promote" => aft::commands::bash_promote::handle(&req, ctx),
        "bash_wait_detach" => aft::commands::bash_wait_detach::handle(&req, ctx),
        "bash_regex_match" => aft::commands::bash_regex_match::handle(&req),
        "bash_kill" => aft::commands::bash_kill::handle(&req, ctx),
        "bash_write" => aft::commands::bash_write::handle(&req, ctx),
        "db_get_state" => aft::commands::state::handle_db_get_state(&req, ctx),
        "db_set_state" => aft::commands::state::handle_db_set_state(&req, ctx),
        "db_get_host_state" => aft::commands::state::handle_db_get_host_state(&req, ctx),
        "db_set_host_state" => aft::commands::state::handle_db_set_host_state(&req, ctx),
        "outline" => aft::commands::outline::handle_outline(&req, ctx),
        "zoom" => aft::commands::zoom::handle_zoom(&req, ctx),
        "read" => aft::commands::read::handle_read(&req, ctx),
        "undo" => aft::commands::undo::handle_undo(&req, ctx),
        "undo_preview" => aft::commands::undo::handle_undo_preview(&req, ctx),
        "edit_history" => aft::commands::edit_history::handle_edit_history(&req, ctx),
        "checkpoint" => aft::commands::checkpoint::handle_checkpoint(&req, ctx),
        "checkpoint_paths" => aft::commands::checkpoint::handle_checkpoint_paths(&req, ctx),
        "restore_checkpoint" => {
            aft::commands::restore_checkpoint::handle_restore_checkpoint(&req, ctx)
        }
        "list_checkpoints" => aft::commands::list_checkpoints::handle_list_checkpoints(&req, ctx),
        "safety_purge" => aft::commands::safety_purge::handle_safety_purge(&req, ctx),
        "safety_purge_paths" => aft::commands::safety_purge::handle_safety_purge_paths(&req, ctx),
        "apply_patch" => aft::commands::apply_patch::handle_apply_patch(&req, ctx),
        "hashline_preflight" => aft::commands::hashline::handle_preflight(&req, ctx),
        "hashline_edit" => aft::commands::hashline::handle_edit(&req, ctx),
        "write" => aft::commands::write::handle_write(&req, ctx),
        "delete_file" => aft::commands::delete_file::handle_delete_file(&req, ctx),
        "move_file" => aft::commands::move_file::handle_move_file(&req, ctx),
        "edit_symbol" => aft::commands::edit_symbol::handle_edit_symbol(&req, ctx),
        "edit_match" => aft::commands::edit_match::handle_edit_match(&req, ctx),
        "batch" => aft::commands::batch::handle_batch(&req, ctx),
        "configure" => aft::root_identity::key::bind_git::foreground(|| {
            let response = aft::commands::configure::handle_configure(&req, ctx);
            if response.success {
                if let Some(retain) = req.params["retain_unrouted_completions"].as_bool() {
                    ctx.bash_background().set_retain_unrouted_completions(retain);
                }
                aft::runtime_drain::standalone_root_configured(ctx);
            }
            response
        }),
        "glob" => aft::commands::glob::handle_glob(&req, ctx),
        "grep" => aft::commands::grep::handle_grep(&req, ctx),
        "semantic_search" => {
            if let Some(response) = wait_for_semantic_index_before_search(&req, ctx) {
                response
            } else {
                aft::commands::semantic_search::handle_semantic_search(&req, ctx)
            }
        }
        "status" => aft::commands::status::handle_status(&req, ctx),
        "list_filters" => aft::commands::list_filters::handle_list_filters(&req, ctx),
        "trust_filter_project" => {
            aft::commands::trust_filter_project::handle_trust_filter_project(&req, ctx)
        }
        "untrust_filter_project" => {
            aft::commands::untrust_filter_project::handle_untrust_filter_project(&req, ctx)
        }
        "call_tree" => aft::commands::call_tree::handle_call_tree(&req, ctx),
        "callers" => aft::commands::callers::handle_callers(&req, ctx),
        "trace_to" => aft::commands::trace_to::handle_trace_to(&req, ctx),
        "trace_to_symbol" => aft::commands::trace_to_symbol::handle_trace_to_symbol(&req, ctx),
        "impact" => aft::commands::impact::handle_impact(&req, ctx),
        "trace_data" => aft::commands::trace_data::handle_trace_data(&req, ctx),
        "move_symbol" => aft::commands::move_symbol::handle_move_symbol(&req, ctx),
        "extract_function" => aft::commands::extract_function::handle_extract_function(&req, ctx),
        "inline_symbol" => aft::commands::inline_symbol::handle_inline_symbol(&req, ctx),
        "inspect" => aft::commands::inspect::handle_inspect(&req, ctx),
        aft::commands::health_digest::HEALTH_DIGEST_OPERATION => {
            aft::commands::health_digest::handle_health_digest(&req, ctx)
        }
        aft::commands::memory_census::MEMORY_CENSUS_OPERATION => {
            aft::commands::memory_census::handle_memory_census(&req, ctx)
        }
        "inspect_tier2_run" => aft::commands::inspect::handle_inspect_tier2_run(&req, ctx),
        "git_conflicts" => aft::commands::conflicts::handle_git_conflicts(ctx, &req),
        "ast_search" => aft::commands::ast_search::handle_ast_search(&req, ctx),
        "ast_replace" => aft::commands::ast_replace::handle_ast_replace(&req, ctx),
        "lsp_diagnostics" => aft::commands::lsp_diagnostics::handle_lsp_diagnostics(&req, ctx),
        "lsp_inspect" => aft::commands::lsp_inspect::handle_lsp_inspect(&req, ctx),
        "lsp_hover" => aft::commands::lsp_hover::handle_lsp_hover(&req, ctx),
        "lsp_goto_definition" => {
            aft::commands::lsp_goto_definition::handle_lsp_goto_definition(&req, ctx)
        }
        "lsp_find_references" => {
            aft::commands::lsp_find_references::handle_lsp_find_references(&req, ctx)
        }
        "lsp_prepare_rename" => {
            aft::commands::lsp_prepare_rename::handle_lsp_prepare_rename(&req, ctx)
        }
        "lsp_rename" => aft::commands::lsp_rename::handle_lsp_rename(&req, ctx),
        // NOTE: "snapshot" must remain in the production binary because integration tests in
        // crates/aft/tests/integration/ spawn the compiled binary as a subprocess and send
        // "snapshot" commands through the stdin/stdout protocol. A #[cfg(test)] gate would
        // only affect unit-test compilation and would not exclude this arm from the binary
        // that integration tests execute. See: crates/aft/tests/integration/safety_test.rs
        "snapshot" => handle_snapshot(&req, ctx),
        "release_edit_registration" => aft::edit_registration::handle_release(&req, ctx),
        _ => {
            aft::slog_warn!("unknown command: {}", req.command);
            Response::error(
                &req.id,
                "unknown_command",
                format!("unknown command: {}", req.command),
            )
        }
    }
}

fn attach_command_for_request(req: &RawRequest) -> String {
    if req.command == "tool_call" {
        req.params
            .get("name")
            .and_then(|value| value.as_str())
            .unwrap_or("tool_call")
            .to_string()
    } else {
        req.command.clone()
    }
}

fn standalone_log_session(req: &RawRequest, ctx: &AppContext) -> Option<log_ctx::SessionContext> {
    let session = req.session_id.clone()?;
    // A standalone client configures its own harness; tool arguments are not
    // an identity source, and requests before configure may not have one.
    let harness = if req.command == "configure" {
        req.params
            .get("harness")
            .and_then(serde_json::Value::as_str)
            .and_then(|label| label.parse::<aft_base::harness::Harness>().ok())
    } else {
        ctx.config().harness.clone()
    };
    let issuer = harness.map(|harness| harness.wire_label());
    Some(log_ctx::SessionContext::new(session, issuer.as_deref()))
}

fn tool_call_name(req: &RawRequest) -> Option<&str> {
    (req.command == "tool_call")
        .then(|| req.params.get("name").and_then(serde_json::Value::as_str))
        .flatten()
}

fn deferred_tool_call_name(req: &RawRequest) -> Option<&str> {
    let name = tool_call_name(req)?;
    let bare_name = name.strip_prefix("aft_").unwrap_or(name);
    (matches!(
        bare_name,
        "search" | "grep" | "inspect" | "read" | "bash" | "powershell"
    ) || aft::commands::lsp_navigation::is_lsp_navigation_command(bare_name))
    .then_some(name)
}

fn is_semantic_search_request(req: &RawRequest) -> bool {
    req.command == "semantic_search" || tool_call_name(req).is_some_and(|name| name == "search")
}

fn cancelled_deferred_response(request_id: &str, command: &str) -> Response {
    Response::error(
        request_id,
        "request_cancelled",
        format!("{command} request cancelled because its route closed."),
    )
}

fn cancelled_semantic_search_response(request_id: &str) -> Response {
    cancelled_deferred_response(request_id, "Search")
}

fn handle_dispatch_deferred(req: RawRequest, ctx: Arc<AppContext>) -> DispatchOutcome {
    let request_id = req.id.clone();
    let shutdown_request_id = request_id.clone();
    let session_id = req.session().to_string();
    let attach_command = attach_command_for_request(&req);
    let shutdown_command = attach_command.clone();
    let cancellation = aft::executor::JobCancellation::new();
    let worker_cancellation = cancellation.clone();
    let worker_log_session = standalone_log_session(&req, &ctx);
    let disconnected_request_id = request_id.clone();
    let (tx, rx) = mpsc::sync_channel(1);
    let admitted_config = ctx.config();
    let history = standalone_offload_history(&req, &ctx, &admitted_config);
    let ask_route = aft::access_policy::capture_ask_route();
    #[cfg(test)]
    let probe = DEFERRED_DISPATCH_PROBE.with(|probe| probe.borrow_mut().take());
    thread::spawn(move || {
        run_with_history(history, || {
            let _ask_route = ask_route.install();
            let _cancellation = aft::executor::install_job_cancellation(worker_cancellation);
            let _config_pin = ctx.pin_config_to(admitted_config);
            #[cfg(test)]
            if let Some(probe) = probe {
                probe(&ctx);
            }
            let command = req.command.clone();
            let id = req.id.clone();
            complete_deferred_dispatch(
                &id,
                &command,
                tx,
                || log_ctx::with_context(worker_log_session, || dispatch(req, &ctx)),
                wake_standalone_loop_for_deferred_response,
            );
        })
    });

    DispatchOutcome::Deferred(
        PendingResponse::polling(
            request_id,
            session_id,
            attach_command,
            Box::new(move |_| match rx.try_recv() {
                Ok(response) => Some(response),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some(Response::error(
                    &disconnected_request_id,
                    "internal_error",
                    "deferred request worker disconnected before producing a response",
                )),
            }),
        )
        .with_cancellation(cancellation)
        .with_shutdown(Box::new(move |_| {
            cancelled_deferred_response(&shutdown_request_id, &shutdown_command)
        })),
    )
}

fn complete_deferred_dispatch(
    id: &str,
    command: &str,
    tx: mpsc::SyncSender<Response>,
    work: impl FnOnce() -> Response,
    wake: impl FnOnce(),
) {
    let _wake = CompletionWake(Some(wake));
    // Disconnect before waking if anything after dispatch unexpectedly unwinds.
    let tx = tx;
    let response = catch_unwind(AssertUnwindSafe(work))
        .unwrap_or_else(|payload| dispatch_panic_response(id, command, payload.as_ref()));
    let _ = tx.send(response);
}

struct CompletionWake<W: FnOnce()>(Option<W>);

impl<W: FnOnce()> Drop for CompletionWake<W> {
    fn drop(&mut self) {
        if let Some(wake) = self.0.take() {
            wake();
        }
    }
}

fn cancel_request_target(req: &RawRequest) -> Option<&str> {
    req.params
        .get("id")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            req.params
                .get("params")
                .and_then(|params| params.get("id"))
                .and_then(serde_json::Value::as_str)
        })
        .filter(|id| !id.is_empty())
}

fn handle_cancel_request(req: &RawRequest, pending: &mut PendingResponses) -> Response {
    let Some(request_id) = cancel_request_target(req) else {
        return Response::error(
            &req.id,
            "invalid_request",
            "cancel_request: missing required string param 'id'",
        );
    };
    Response::success(
        &req.id,
        serde_json::json!({
            "cancelled": pending.cancel_request(request_id),
            "request_id": request_id,
        }),
    )
}

fn dispatch_outcome(req: RawRequest, ctx: &Arc<AppContext>) -> DispatchOutcome {
    let mut deferred = None;
    let response = with_standalone_history(req, ctx, |req| {
        aft::native_route::with_native_route(req, ctx, |req, _| {
            match dispatch_outcome_on_route(req, ctx) {
                DispatchOutcome::Immediate(response) => response,
                DispatchOutcome::Deferred(pending) => {
                    deferred = Some(pending);
                    Response::success("native-deferred", serde_json::json!({}))
                }
            }
        })
    });
    deferred
        .map(DispatchOutcome::Deferred)
        .unwrap_or(DispatchOutcome::Immediate(response))
}

fn dispatch_outcome_on_route(req: RawRequest, ctx: &Arc<AppContext>) -> DispatchOutcome {
    // Inspect applies the policy inside its independently timed deferred body.
    let name = tool_call_name(&req).unwrap_or(&req.command);
    if !matches!(name, "inspect" | "aft_inspect") {
        if req.worker_session() {
            ctx.note_rust_analyzer_session_on_request_loop(RustAnalyzerSession::Worker);
        } else if aft::tool_gate::gating_name(name, &req.params).is_some()
            || aft::commands::lsp_navigation::is_lsp_navigation_command(name)
        {
            ctx.note_rust_analyzer_session_on_request_loop(RustAnalyzerSession::Head);
        }
    }
    // The request is admitted here: pin the published config so every handler
    // below, and every worker thread a deferred handler starts, uses this
    // snapshot even if a live config reload publishes while it runs.
    let _config_pin = ctx.pin_config();
    // Some requests below are answered without `dispatch`, or hand what is
    // installed here on to their worker thread.
    let _read_deny = ctx.read_deny_guard();
    let _shares = ctx.network_share_guard(&req.id);
    let _own_workspace = ctx.own_workspace_guard();
    let _judged = ctx.judged_request_guard();
    aft::commands::tool_call::register_dispatch(dispatch);
    if is_semantic_search_request(&req)
        || req.command == "grep"
        || deferred_tool_call_name(&req).is_some()
    {
        return handle_dispatch_deferred(req, Arc::clone(ctx));
    }
    if req.command == "inspect" {
        return aft::commands::inspect::handle_inspect_deferred(&req, Arc::clone(ctx));
    }
    if aft::commands::lsp_navigation::is_lsp_navigation_command(&req.command) {
        return aft::commands::lsp_navigation::handle_lsp_navigation_deferred(
            &req,
            Arc::clone(ctx),
        );
    }
    if matches!(req.command.as_str(), "bash" | "powershell") {
        // A plain `cat` runs as a read, so the output of a session's first
        // command already has to match the edit tool its host registered.
        if let Err(refusal) = aft::edit_registration::bind(&req, ctx) {
            return DispatchOutcome::Immediate(refusal);
        }
        if ctx.database_runtime_pending(&req.command) {
            return DispatchOutcome::Immediate(AppContext::database_initializing_refusal(&req.id));
        }
        // A top-level bash request is a model's bash call sent straight from a
        // plugin; the tool-call runner and subc reach the bash handler through
        // `dispatch` and observe their own calls, so only this entry observes.
        let repeat = aft::commands::bash_orchestrate::raw_bash_repeat(&req);
        let outcome = if aft::commands::bash_orchestrate::foreground_orchestrate_enabled(&req) {
            // This path skips `dispatch`, but a rewritten command can edit files.
            let spawn_response = {
                let _finish_undo_steps = aft::run_tool_call::FinishUndoSteps(ctx);
                aft::commands::bash::handle(&req, ctx)
            };
            aft::commands::bash_orchestrate::build_bash_outcome_with_wake(
                &req,
                ctx,
                spawn_response,
                wake_standalone_loop_for_deferred_response,
            )
        } else {
            DispatchOutcome::Immediate(dispatch(req, ctx))
        };
        return repeat.observe_outcome(ctx, outcome);
    }
    if req.command == "read" {
        return aft::commands::read::build_read_outcome(req, ctx);
    }
    if offloads_full_validation(&req, ctx) {
        return dispatch_with_offloaded_validation(req, Arc::clone(ctx));
    }
    DispatchOutcome::Immediate(dispatch(req, ctx))
}

fn dispatch_with_pending_admission(
    req: RawRequest,
    ctx: &Arc<AppContext>,
    pending: &mut PendingResponses,
) -> DispatchOutcome {
    if let Some(response) = duplicate_pending_response(&req, pending) {
        return DispatchOutcome::Immediate(response);
    }
    if req.command == "cancel_request" {
        DispatchOutcome::Immediate(handle_cancel_request(&req, pending))
    } else {
        dispatch_outcome(req, ctx)
    }
}

fn duplicate_pending_response(req: &RawRequest, pending: &PendingResponses) -> Option<Response> {
    pending
        .contains(&req.id)
        .then(|| duplicate_request_response(&req.id))
}

fn duplicate_request_response(id: &str) -> Response {
    Response::error(
        id,
        "duplicate_request_id",
        "request id is already pending on this connection",
    )
}

fn params_request_full_validation(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(map) => map.iter().any(|(key, value)| {
            (key == "validate" && value.as_str() == Some("full"))
                || params_request_full_validation(value)
        }),
        serde_json::Value::Array(items) => items.iter().any(params_request_full_validation),
        _ => false,
    }
}

/// True when a request is a file mutation that may block on the project type
/// checker: `validate_on_edit: "full"` in config, or `validate: "full"`
/// anywhere in its params (direct commands carry it at the top level,
/// `tool_call` nests it under `arguments`).
fn offloads_full_validation(req: &RawRequest, ctx: &AppContext) -> bool {
    use aft_tools::command_lane_policy::{command_may_run_checker, tool_may_run_checker};
    let mutation = if req.command == "tool_call" {
        tool_call_name(req).is_some_and(tool_may_run_checker)
    } else {
        command_may_run_checker(&req.command)
    };
    mutation
        && (ctx.config().validate_on_edit.as_deref() == Some("full")
            || params_request_full_validation(&req.params))
}

/// Commands the standalone loop still answers while an offloaded edit waits on
/// its type checker. They are cheap and never touch project files, so answering
/// them before the edit's response cannot change what the edit wrote or
/// reports. Every other request is held until the edit's response is written.
fn is_served_during_pending_validation(command: &str) -> bool {
    matches!(
        command,
        "status"
            | "ping"
            | "version"
            | "cancel_request"
            | "bash_drain_completions"
            | "bash_ack_completions"
    )
}

enum OffloadedEditEvent {
    ValidationStarted,
    Finished(thread::Result<Response>),
}

/// Run a file mutation on a worker thread, but keep the request loop blocked
/// on it until its write, format and syntax check are done. Once the edit
/// reaches the external type checker, return a deferred response so the loop
/// can answer `status` and bash completion polls while the checker runs.
///
/// A mutation that never reaches the checker step (preview, request error,
/// or `validate: "off"` overriding the config) completes before this function returns and
/// is answered immediately, exactly like the inline path. A panic before the
/// checker is re-raised on the loop thread so the existing dispatch-panic
/// shutdown applies unchanged.
fn dispatch_with_offloaded_validation(req: RawRequest, ctx: Arc<AppContext>) -> DispatchOutcome {
    let request_id = req.id.clone();
    let session_id = req.session().to_string();
    let attach_command = attach_command_for_request(&req);
    let worker_log_session = standalone_log_session(&req, &ctx);
    let (tx, rx) = mpsc::channel::<OffloadedEditEvent>();
    let started_tx = tx.clone();
    let admitted_config = ctx.config();
    let history = standalone_offload_history(&req, &ctx, &admitted_config);
    let ask_route = aft::access_policy::capture_ask_route();
    thread::spawn(move || {
        run_with_history(history, || {
            let _ask_route = ask_route.install();
            let _wake = CompletionWake(Some(wake_standalone_loop_for_deferred_response));
            let tx = tx;
            let _config_pin = ctx.pin_config_to(admitted_config);
            let result = catch_unwind(AssertUnwindSafe(|| {
                aft::edit::with_full_validation_start_hook(
                    Box::new(move || {
                        let _ = started_tx.send(OffloadedEditEvent::ValidationStarted);
                    }),
                    || log_ctx::with_context(worker_log_session, || dispatch(req, &ctx)),
                )
            }));
            let _ = tx.send(OffloadedEditEvent::Finished(result));
        })
    });

    match rx.recv() {
        Ok(OffloadedEditEvent::Finished(Ok(response))) => DispatchOutcome::Immediate(response),
        Ok(OffloadedEditEvent::Finished(Err(payload))) => std::panic::resume_unwind(payload),
        Ok(OffloadedEditEvent::ValidationStarted) => {
            offloaded_validation_pending(request_id, session_id, attach_command, rx)
        }
        Err(mpsc::RecvError) => {
            DispatchOutcome::Immediate(offloaded_edit_disconnected(&request_id))
        }
    }
}

fn offloaded_edit_disconnected(request_id: &str) -> Response {
    Response::error(
        request_id,
        "internal_error",
        "edit worker disconnected before producing a response",
    )
}

fn offloaded_edit_response(
    request_id: &str,
    command: &str,
    event: Result<OffloadedEditEvent, mpsc::RecvError>,
) -> Option<Response> {
    match event {
        Ok(OffloadedEditEvent::Finished(Ok(response))) => Some(response),
        Ok(OffloadedEditEvent::Finished(Err(payload))) => {
            let message = panic_payload_message(payload.as_ref());
            aft::slog_error!(
                "command '{}' panicked during validation: {}",
                command,
                message
            );
            Some(Response::error(
                request_id,
                "internal_error",
                format!("command '{command}' panicked: {message}"),
            ))
        }
        // The start hook is one-shot, so a second start event cannot arrive.
        Ok(OffloadedEditEvent::ValidationStarted) => None,
        Err(mpsc::RecvError) => Some(offloaded_edit_disconnected(request_id)),
    }
}

fn offloaded_validation_pending(
    request_id: String,
    session_id: String,
    attach_command: String,
    rx: mpsc::Receiver<OffloadedEditEvent>,
) -> DispatchOutcome {
    let rx = Arc::new(std::sync::Mutex::new(rx));
    let poll_rx = Arc::clone(&rx);
    let poll_request_id = request_id.clone();
    let poll_command = attach_command.clone();
    let shutdown_request_id = request_id.clone();
    let shutdown_command = attach_command.clone();
    DispatchOutcome::Deferred(
        PendingResponse::polling(
        request_id,
        session_id,
        attach_command,
        Box::new(move |_| {
            let rx = poll_rx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match rx.try_recv() {
                Ok(event) => offloaded_edit_response(&poll_request_id, &poll_command, Ok(event)),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    offloaded_edit_response(&poll_request_id, &poll_command, Err(mpsc::RecvError))
                }
            }
        }),
    )
        .with_validation_barrier()
        // The file is already written; cancelling the checker would only hide
        // its result, so the edit is not cancellable once deferred.
        // At shutdown, wait for the checker (bounded by
        // `type_checker_timeout_secs`) so the client still receives the real
        // edit result instead of a cancellation for a write that happened.
        .with_shutdown(Box::new(move |_| {
            let rx = rx.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                if let Some(response) =
                    offloaded_edit_response(&shutdown_request_id, &shutdown_command, rx.recv())
                {
                    return response;
                }
            }
        })),
    )
}

fn handle_echo(req: &RawRequest) -> Response {
    match <EchoParams as serde::Deserialize>::deserialize(&req.params) {
        Ok(params) => Response::success(&req.id, serde_json::json!({ "message": params.message })),
        Err(e) => Response::error(
            &req.id,
            "invalid_request",
            format!("echo: invalid params: {}", e),
        ),
    }
}

/// Optional readiness wait used by semantic-search test runs.
fn wait_for_semantic_index_before_search(req: &RawRequest, ctx: &AppContext) -> Option<Response> {
    if std::env::var_os("AFT_WAIT_FOR_SEMANTIC_READY").is_none() || !ctx.config().indexes.semantic {
        return None;
    }

    let timeout_ms = std::env::var("AFT_WAIT_FOR_SEMANTIC_READY_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(600_000);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);

    loop {
        if aft::executor::current_job_cancelled() {
            return Some(cancelled_semantic_search_response(&req.id));
        }

        match ctx
            .semantic_index_status()
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            SemanticIndexStatus::Ready { .. }
            | SemanticIndexStatus::Disabled
            | SemanticIndexStatus::Off(_)
            | SemanticIndexStatus::Failed(_) => return None,
            SemanticIndexStatus::Building { stage, .. } => {
                if Instant::now() >= deadline {
                    return Some(Response::error(
                        &req.id,
                        "semantic_index_timeout",
                        format!(
                            "semantic index did not become ready before semantic_search within {timeout_ms}ms (stage: {stage})"
                        ),
                    ));
                }
            }
        }

        let sleep_for = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(250));
        if let Some(cancellation) = aft::executor::current_job_cancellation() {
            if cancellation.wait_for_cancellation(sleep_for) {
                return Some(cancelled_semantic_search_response(&req.id));
            }
        } else {
            thread::sleep(sleep_for);
        }
    }
}

/// Test-only command: snapshot a file into the backup store.
///
/// Params: `file` (string, required) — path to snapshot.
/// Returns: `{ backup_id }`.
fn handle_snapshot(req: &RawRequest, ctx: &AppContext) -> Response {
    let file = match req.params.get("file").and_then(|v| v.as_str()) {
        Some(f) => f,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                "snapshot: missing required param 'file'",
            );
        }
    };

    let path = match ctx.validate_path(&req.id, std::path::Path::new(file)) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let path = path.as_path();
    let mut backup = ctx.backup().lock();

    match backup.snapshot(req.session(), path, "manual snapshot") {
        Ok(id) => Response::success(&req.id, serde_json::json!({ "backup_id": id })),
        Err(e) => Response::error(&req.id, e.code(), e.to_string()),
    }
}

fn write_response(ctx: &AppContext, response: &Response) -> io::Result<()> {
    let stdout_writer = ctx.stdout_writer();
    let mut writer = stdout_writer
        .lock()
        .map_err(|_| io::Error::other("stdout writer lock poisoned"))?;
    write_response_to_writer(&mut *writer, response)
}

fn write_response_to_writer(writer: &mut impl Write, response: &Response) -> io::Result<()> {
    // A serialization failure must not leave a prefix before the next NDJSON frame.
    let bytes = serde_json::to_vec(response)?;
    writer.write_all(&bytes)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    if let Some(text) = response
        .data
        .get("text")
        .and_then(serde_json::Value::as_str)
    {
        response.notices.acknowledge_written_text(text);
    }
    Ok(())
}

fn parse_transport_request(line: &str) -> serde_json::Result<(RawRequest, bool)> {
    let mut raw: serde_json::Value = serde_json::from_str(line)?;
    let handles_progress = raw
        .as_object_mut()
        .and_then(|body| body.remove("handles_progress"))
        .map(serde_json::from_value::<bool>)
        .transpose()?
        .unwrap_or(false);
    serde_json::from_value(raw).map(|req| (req, handles_progress))
}

fn parse_error_request_id(line: &str) -> String {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|value| value.get("id")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| "_parse_error".to_string())
}

fn recoverable_stdin_error(error: &io::Error) -> Option<Response> {
    if let Some(oversized) = error
        .get_ref()
        .and_then(|cause| cause.downcast_ref::<OversizedLine>())
    {
        return Some(Response::error(
            "_parse_error",
            "request_too_large",
            oversized.to_string(),
        ));
    }
    // The bounded reader drains the invalid line before admitting the next frame.
    (error.kind() == io::ErrorKind::InvalidData)
        .then(|| Response::error("_parse_error", "parse_error", "request is not valid UTF-8"))
}

fn input_queue_full_response(id: &str) -> Response {
    Response::error(
        id,
        "request_queue_full",
        "request queue is full while validation is pending; retry after the current edit finishes",
    )
}

#[cfg(test)]
mod mutation_index_membership_tests {}

#[cfg(test)]
mod core_framing_tests {
    use super::*;

    #[test]
    fn standalone_configure_git_timeout_acknowledges_without_a_path_key() {
        use aft::root_identity::key::bind_git;
        let _env = crate::test_env::process_env_lock();
        let _git = aft_base::test_env::hermetic_git_env_guard();
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::write(root.join("hello.rs"), "fn hello() {}\n").unwrap();
        let config = crate::context_storage::isolate(Config::default());
        let storage = config.storage_dir.clone().unwrap();
        let ctx = AppContext::new(Box::new(aft::parser::TreeSitterProvider::new()), config)
            .with_test_checkpoint_store();
        let request = |command: &str, params| RawRequest {
            id: command.into(),
            command: command.into(),
            params,
            session_id: Some("deadline".into()),
            lsp_hints: None,
        };
        let response = bind_git::expired_for_test(|| {
            dispatch(
                request(
                    "configure",
                    serde_json::json!({
                        "project_root": root, "harness": "opencode", "storage_dir": storage,
                    }),
                ),
                &ctx,
            )
        });
        assert!(response.success, "{}", response.data);
        assert_eq!(response.data["project_root"], root.display().to_string());
        assert!(response.data["warnings"].is_array());
        assert!(response.data["warnings_pending"].is_boolean());
        assert!(response.data["config_dropped_keys"].is_array());
        assert_eq!(
            ctx.artifact_identity_provisional_reason().as_deref(),
            Some(bind_git::TIMED_OUT)
        );
        assert!(aft::root_identity::read(&root, &storage).unwrap().is_none());
        assert!(ctx.cached_artifact_cache_key(&root).is_none());
        assert!(!storage.join("data").exists());
        assert!(dispatch(request("ping", serde_json::json!({})), &ctx).success);
        let read = dispatch(
            request("read", serde_json::json!({"file": root.join("hello.rs")})),
            &ctx,
        );
        assert!(read.success, "{}", read.data);
    }

    #[test]
    fn input_limit_refusals_preserve_error_envelope_and_correlation_rules() {
        let error = io::Error::new(
            io::ErrorKind::InvalidData,
            OversizedLine {
                limit: MAX_LINE_BYTES,
            },
        );
        let oversized = recoverable_stdin_error(&error).unwrap();
        assert_eq!(oversized.id, "_parse_error");
        assert_eq!(oversized.data["code"], "request_too_large");
        assert_eq!(oversized.data["message"], "request exceeds the 64 MiB (67108864 bytes) input limit; split it into smaller requests");
        assert!(!oversized.success);
        let held = input_queue_full_response("held-id");
        assert_eq!(held.id, "held-id");
        assert_eq!(held.data["code"], "request_queue_full");
        assert_eq!(held.data["message"], "request queue is full while validation is pending; retry after the current edit finishes");
        assert_eq!(
            serde_json::to_value(held)
                .unwrap()
                .as_object()
                .unwrap()
                .len(),
            4
        );
    }

    #[test]
    fn duplicate_pending_id_is_rejected_before_dispatch_across_sessions() {
        let ctx = Arc::new(
            AppContext::new(
                Box::new(aft::parser::TreeSitterProvider::new()),
                crate::context_storage::isolate(Config::default()),
            )
            .with_test_checkpoint_store(),
        );
        let mut pending = PendingResponses::default();
        pending
            .register(PendingResponse::polling(
                "shared-id".into(),
                "first-session".into(),
                "read".into(),
                Box::new(|_| {
                    Some(Response::success(
                        "shared-id",
                        serde_json::json!({"original":true}),
                    ))
                }),
            ))
            .unwrap_or_else(|_| panic!("pending request id must be unique"));
        let dispatched = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&dispatched);
        DISPATCH_CONFIG_PROBE.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |_| {
                observed.store(true, Ordering::SeqCst);
            }))
        });
        let request: RawRequest = serde_json::from_value(
            serde_json::json!({"id":"shared-id","session_id":"second-session","command":"ping"}),
        )
        .unwrap();
        let outcome = dispatch_with_pending_admission(request, &ctx, &mut pending);
        DISPATCH_CONFIG_PROBE.with(|slot| slot.borrow_mut().take());
        assert!(
            !dispatched.load(Ordering::SeqCst),
            "duplicate rejection must precede dispatch work"
        );
        let DispatchOutcome::Immediate(response) = outcome else {
            panic!("duplicate must be refused immediately")
        };
        assert_eq!(response.data["code"], "duplicate_request_id");
        assert_eq!(pending.poll_ready(&ctx)[0].response.data["original"], true);
        let reused: RawRequest =
            serde_json::from_value(serde_json::json!({"id":"shared-id","command":"ping"})).unwrap();
        let DispatchOutcome::Immediate(reused) =
            dispatch_with_pending_admission(reused, &ctx, &mut pending)
        else {
            panic!("ping is immediate")
        };
        assert!(reused.success, "an id may be reused after its terminal");
    }

    #[test]
    fn offloaded_worker_wakes_loop_after_finishing() {
        let (wake_tx, wake_rx) = crossbeam_channel::bounded(1);
        DEFERRED_RESPONSE_WAKER
            .set(wake_tx)
            .expect("only this test installs the standalone waker");
        let ctx = Arc::new(
            AppContext::new(
                Box::new(aft::parser::TreeSitterProvider::new()),
                crate::context_storage::isolate(Config::default()),
            )
            .with_test_checkpoint_store(),
        );
        let req: RawRequest = serde_json::from_value(
            serde_json::json!({"id":"wake", "command":"echo", "message":"finished"}),
        )
        .unwrap();
        let result = dispatch_with_offloaded_validation(req, ctx);
        let DispatchOutcome::Immediate(response) = result else {
            panic!("echo completes before validation")
        };
        assert_eq!(response.data["message"], "finished");
        wake_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("worker completion must wake the loop");
    }

    #[test]
    fn pending_finalization_retains_admission_config() {
        let ctx = AppContext::new(
            Box::new(aft::parser::TreeSitterProvider::new()),
            crate::context_storage::isolate(Config::default()),
        )
        .with_test_checkpoint_store();
        let mut pending = PendingResponses::default();
        pending
            .register(
                PendingResponse::polling(
                    "pinned".into(),
                    "s".into(),
                    "ping".into(),
                    Box::new(|_| Some(Response::success("pinned", serde_json::json!({})))),
                )
                .with_admitted_config(ctx.config()),
            )
            .unwrap_or_else(|_| panic!("pending request id must be unique"));
        ctx.update_config(|config| {
            config.file_access.outside_project = aft_base::config::OutsideProject::Refuse
        });
        finalize_ready_pending(&ctx, &mut pending, |_| {
            assert!(
                ctx.config().file_access.outside_project == aft_base::config::OutsideProject::Ask,
                "finalization must use admission config"
            );
            Ok(())
        })
        .unwrap();
        assert_eq!(
            ctx.config().file_access.outside_project,
            aft_base::config::OutsideProject::Refuse
        );
    }

    #[test]
    fn deferred_panic_delivers_detail_and_wakes() {
        let (tx, rx) = mpsc::sync_channel(1);
        let woke = std::cell::Cell::new(false);
        let _ = catch_unwind(AssertUnwindSafe(|| {
            complete_deferred_dispatch(
                "panic-id",
                "search",
                tx,
                || panic!("worker detail"),
                || woke.set(true),
            )
        }));
        assert!(woke.get(), "panic completion must wake the loop");
        let response = rx
            .try_recv()
            .expect("panic must produce a correlated response");
        assert_eq!(response.id, "panic-id");
        assert_eq!(response.data["code"], "internal_error");
        assert!(response.data["message"]
            .as_str()
            .unwrap()
            .contains("worker detail"));
    }

    #[test]
    fn serialization_failure_leaves_writer_untouched() {
        let mut writer = b"previous\n".to_vec();
        let response = Response::success("bad", serde_json::json!([1, 2]));
        assert!(write_response_to_writer(&mut writer, &response).is_err());
        assert_eq!(writer, b"previous\n");
        write_response_to_writer(
            &mut writer,
            &Response::success("good", serde_json::json!({})),
        )
        .unwrap();
        assert_eq!(std::str::from_utf8(&writer).unwrap().lines().count(), 2);
    }

    #[test]
    fn malformed_request_preserves_only_string_id() {
        assert_eq!(parse_error_request_id(r#"{"id":"mine"}"#), "mine");
        assert_eq!(parse_error_request_id(r#"{"id":4}"#), "_parse_error");
        assert_eq!(parse_error_request_id(r#"{"id":"mine""#), "_parse_error");
    }

    #[test]
    fn invalid_utf8_line_recovers_before_next_request() {
        let mut lines = io::Cursor::new(b"\xff\n{\"id\":\"ok\",\"command\":\"ping\"}\n").lines();
        let error = lines.next().unwrap().unwrap_err();
        let response =
            recoverable_stdin_error(&error).expect("invalid UTF-8 must not terminate the loop");
        assert!(!response.success);
        let next: RawRequest = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        assert_eq!(next.id, "ok");
        assert!(recoverable_stdin_error(&io::Error::from(io::ErrorKind::BrokenPipe)).is_none());
    }

    #[test]
    fn flattened_values_reproduction() {
        assert!(serde_json::to_vec(&Response::success("null", serde_json::Value::Null)).is_ok());
        assert!(serde_json::to_vec(&Response::success("array", serde_json::json!([]))).is_err());
        assert!(
            serde_json::to_vec(&Response::success("string", serde_json::json!("text"))).is_err()
        );
        let encoded = serde_json::to_string(&Response::success(
            "outer",
            serde_json::json!({"id":"inner","success":false}),
        ))
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(parsed["id"], "inner");
        assert_eq!(parsed["success"], false);
        let req: RawRequest = serde_json::from_value(
            serde_json::json!({"id":"echo", "command":"echo", "message": {"id":"inner"}}),
        )
        .unwrap();
        let response = handle_echo(&req);
        assert!(!response.success);
        assert!(serde_json::to_vec(&response).is_ok());
    }
}

fn write_push_frame(writer: &mut impl Write, frame: &PushFrame) -> io::Result<()> {
    serde_json::to_writer(&mut *writer, frame)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

#[cfg(test)]
fn global_gitignore_env_test_lock() -> &'static std::sync::Mutex<()> {
    use std::sync::{Mutex, OnceLock};
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

#[cfg(test)]
mod pending_response_tests {
    use super::{drain_runtime_events_and_write_pending_to_writer, write_ready_pending_to_writer};
    use aft::bash_background::persistence::{task_paths, write_task, PersistedTask};
    use aft::bash_background::registry::BgTaskSnapshot;
    use aft::bash_background::BgTaskStatus;
    use aft::config::Config;
    use aft::context::{App, AppContext};
    use aft::parser::TreeSitterProvider;
    use aft::protocol::{ConfigureWarningsFrame, PushFrame, RawRequest, Response};
    use aft::response_finalize::{
        attach_bg_completions, finalize_response, PendingResponse, PendingResponses,
    };
    use aft::runtime_registry::RuntimeRegistry;
    use aft_base::harness::Harness;
    use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};
    use tempfile::TempDir;

    struct FinalizeFixture {
        _root: TempDir,
        _storage: TempDir,
        ctx: AppContext,
    }

    fn make_ctx_with_root(root: &Path) -> AppContext {
        AppContext::new(
            Box::new(TreeSitterProvider::new()),
            crate::context_storage::isolate(Config {
                project_root: Some(root.to_path_buf()),
                ..Config::default()
            }),
        )
        .with_test_checkpoint_store()
    }

    fn make_runtime_registry(root: &Path) -> RuntimeRegistry {
        let app = App::default_shared();
        let ctx = Arc::new(
            AppContext::from_app(
                Arc::clone(&app),
                crate::context_storage::isolate(Config {
                    project_root: Some(root.to_path_buf()),
                    ..Config::default()
                }),
            )
            .with_test_checkpoint_store(),
        );
        RuntimeRegistry::standalone(app, ctx)
    }

    fn install_pending_completion(
        ctx: &AppContext,
        storage: &Path,
        root: &Path,
        session_id: &str,
        task_id: &str,
    ) {
        let paths = task_paths(storage, session_id, task_id).unwrap();
        let mut metadata = PersistedTask::starting(
            task_id.to_string(),
            session_id.to_string(),
            "echo done".to_string(),
            root.to_path_buf(),
            Some(root.to_path_buf()),
            None,
            true,
            true,
        );
        metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
        write_task(&paths.json, &metadata).unwrap();
        std::fs::write(&paths.stdout, "done\n").unwrap();
        let registry = ctx.bash_background();
        let harness = Harness::Opencode;
        // The first entry opens the session directory; the task is found in a
        // later batch, regardless of how quickly the filesystem responds.
        registry.set_project_replay_scan_budget_for_test(1, Duration::from_secs(60));
        registry
            .claim_project_replay_batch()
            .expect("fixture replay batch should be available")
            .replay_session_for_project(storage, &harness, session_id, root)
            .unwrap();

        // The fixture bypasses configure, which normally resumes the scan in
        // later maintenance steps. Finish enough batches to queue the completion.
        let deadline = Instant::now() + Duration::from_secs(15);
        while !registry.has_completions_for_session(Some(session_id)) {
            assert!(
                registry.project_replay_pending(storage, root),
                "replay finished without queuing {task_id}"
            );
            assert!(
                registry.project_replay_retry_at().is_none(),
                "replay could not scan the fixture for {task_id}"
            );
            assert!(Instant::now() < deadline, "replay did not queue {task_id}");
            registry
                .claim_project_replay_batch()
                .expect("fixture replay batch should be available")
                .continue_project_replay(storage, &harness, session_id, root, false)
                .unwrap();
        }
    }

    fn fixture_with_completion_and_status(session_id: &str, task_id: &str) -> FinalizeFixture {
        let root = TempDir::new().unwrap();
        let storage = TempDir::new().unwrap();
        let ctx = make_ctx_with_root(root.path());
        install_pending_completion(&ctx, storage.path(), root.path(), session_id, task_id);
        ctx.update_status_bar_todos(Some(6));
        FinalizeFixture {
            _root: root,
            _storage: storage,
            ctx,
        }
    }

    fn line_values(writer: &[u8]) -> Vec<serde_json::Value> {
        let output = std::str::from_utf8(writer).unwrap();
        output
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    const WAIT_DETACH_COMMAND: &str = "sleep 1.5 && echo detached";

    fn wait_for_snapshot(
        ctx: &AppContext,
        root: &Path,
        storage: &Path,
        session_id: &str,
        task_id: &str,
        predicate: impl Fn(&BgTaskSnapshot) -> bool,
    ) -> BgTaskSnapshot {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(snapshot) =
                ctx.bash_background()
                    .status(task_id, session_id, Some(root), Some(storage), 1024)
            {
                if predicate(&snapshot) {
                    return snapshot;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for snapshot for {task_id}"
            );
            thread::sleep(Duration::from_millis(25));
        }
    }

    #[test]
    fn finalize_response_matches_inline_finalizers() {
        let session_id = "session-finalize";
        let inline_fixture =
            fixture_with_completion_and_status(session_id, "bash-0000000000000501");
        let mut inline = Response::success("req-finalize", serde_json::json!({"value": true}));
        attach_bg_completions(&mut inline, &inline_fixture.ctx, session_id, "read");

        let helper_fixture =
            fixture_with_completion_and_status(session_id, "bash-0000000000000501");
        let mut helper = Response::success("req-finalize", serde_json::json!({"value": true}));
        finalize_response(&mut helper, &helper_fixture.ctx, session_id, "read");

        // Recovered previews include output-file pointers. Compare their content
        // without treating the two fixtures' private storage roots as a mismatch.
        let normalize = |response: &Response, storage: &Path| {
            let mut value = serde_json::to_value(response).unwrap();
            let preview = value["bg_completions"][0]["output_preview"]
                .as_str()
                .unwrap_or_else(|| panic!("missing completion preview: {value}"));
            let root = storage.display().to_string();
            assert!(
                preview.contains(&root),
                "recovery pointers missing: {preview}"
            );
            value["bg_completions"][0]["output_preview"] =
                serde_json::json!(preview.replace(&root, "<storage>"));
            value
        };
        assert_eq!(
            normalize(&helper, helper_fixture._storage.path()),
            normalize(&inline, inline_fixture._storage.path())
        );
        assert_eq!(
            helper.data["bg_completions"][0]["task_id"],
            "bash-0000000000000501"
        );
        assert!(helper.data.get("status_bar").is_none());
    }

    #[test]
    fn pending_registry_writes_once_after_resolution_and_finalizes() {
        let session_id = "session-registry";
        let fixture = fixture_with_completion_and_status(session_id, "bash-0000000000000502");
        let mut pending = PendingResponses::default();
        let poll_calls = Arc::new(AtomicUsize::new(0));
        let calls_for_poll = Arc::clone(&poll_calls);
        pending
            .register(PendingResponse::polling(
                "pending-registry".to_string(),
                session_id.to_string(),
                "read".to_string(),
                Box::new(move |_| {
                    let next = calls_for_poll.fetch_add(1, Ordering::SeqCst) + 1;
                    if next <= 2 {
                        None
                    } else {
                        Some(Response::success(
                            "pending-registry",
                            serde_json::json!({"ready": true}),
                        ))
                    }
                }),
            ))
            .unwrap_or_else(|_| panic!("pending request id must be unique"));

        let mut writer = Vec::new();
        for expected_calls in 1..=2 {
            assert_eq!(
                write_ready_pending_to_writer(&fixture.ctx, &mut pending, &mut writer).unwrap(),
                0
            );
            assert!(writer.is_empty());
            assert_eq!(poll_calls.load(Ordering::SeqCst), expected_calls);
        }

        assert_eq!(
            write_ready_pending_to_writer(&fixture.ctx, &mut pending, &mut writer).unwrap(),
            1
        );
        assert!(pending.is_empty());
        assert_eq!(poll_calls.load(Ordering::SeqCst), 3);
        let values = line_values(&writer);
        assert_eq!(values.len(), 1);
        assert_eq!(values[0]["id"], "pending-registry");
        assert_eq!(
            values[0]["bg_completions"][0]["task_id"],
            "bash-0000000000000502"
        );
        assert!(values[0].get("status_bar").is_none());

        assert_eq!(
            write_ready_pending_to_writer(&fixture.ctx, &mut pending, &mut writer).unwrap(),
            0
        );
        assert_eq!(line_values(&writer).len(), 1);
        assert_eq!(poll_calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn wait_true_detach_signal_finalizes_early_and_keeps_completion_reminder() {
        let root = TempDir::new().unwrap();
        let storage = TempDir::new().unwrap();
        let ctx = AppContext::new(
            Box::new(TreeSitterProvider::new()),
            crate::context_storage::isolate(Config {
                project_root: Some(root.path().to_path_buf()),
                storage_dir: Some(storage.path().to_path_buf()),
                ..Config::default()
            }),
        )
        .with_test_checkpoint_store();
        let frames = Arc::new(Mutex::new(Vec::<PushFrame>::new()));
        let frames_for_sender = Arc::clone(&frames);
        ctx.set_progress_sender(Some(Arc::new(Box::new(move |frame| {
            frames_for_sender.lock().unwrap().push(frame);
        }))));
        let session_id = "session-wait-detach";
        let request = RawRequest {
            id: "wait-detach".to_string(),
            command: "bash".to_string(),
            lsp_hints: None,
            session_id: Some(session_id.to_string()),
            params: serde_json::json!({
                "command": WAIT_DETACH_COMMAND,
                "timeout": 10_000,
                "foreground_orchestrate": true,
                "block_to_completion": true,
                "wait": true,
                "notify_on_completion": false,
                "compressed": true,
            }),
        };
        let spawn_response = aft::commands::bash::handle(&request, &ctx);
        assert!(spawn_response.success);
        assert_eq!(spawn_response.data["status"], serde_json::json!("running"));
        let task_id = spawn_response.data["task_id"].as_str().unwrap().to_string();
        let outcome =
            aft::commands::bash_orchestrate::build_bash_outcome(&request, &ctx, spawn_response);
        let mut pending = PendingResponses::default();
        match outcome {
            aft::response_finalize::DispatchOutcome::Deferred(pending_response) => {
                pending
                    .register(pending_response)
                    .unwrap_or_else(|_| panic!("pending request id must be unique"));
            }
            aft::response_finalize::DispatchOutcome::Immediate(response) => {
                panic!("expected deferred wait-mode bash, got immediate response: {response:?}");
            }
        }

        let mut writer = Vec::new();
        assert_eq!(
            write_ready_pending_to_writer(&ctx, &mut pending, &mut writer).unwrap(),
            0
        );
        assert!(writer.is_empty());

        let detach = super::dispatch(
            RawRequest {
                id: "wait-detach-signal".to_string(),
                command: "bash_wait_detach".to_string(),
                lsp_hints: None,
                session_id: Some(session_id.to_string()),
                params: serde_json::json!({}),
            },
            &ctx,
        );
        assert!(detach.success);
        assert_eq!(detach.data["detached"], serde_json::json!(true));

        assert_eq!(
            write_ready_pending_to_writer(&ctx, &mut pending, &mut writer).unwrap(),
            1
        );
        let values = line_values(&writer);
        let response = values.last().unwrap();
        let output = response["output"].as_str().unwrap();
        assert_eq!(response["id"], serde_json::json!("wait-detach"));
        assert_eq!(response["status"], serde_json::json!("running"));
        assert!(output.contains(&task_id));
        assert!(output.contains("Detached because a user message arrived."));
        assert!(output.contains("AFT kills this task at "), "{output}");
        assert!(
            output.contains("when it has run 10s (the `timeout` you passed)"),
            "{output}"
        );
        // That detaching never extends an explicit timeout is asserted on the
        // registry in commands::bash tests; its test-only accessor is not
        // visible to this binary's tests.
        assert!(pending.is_empty());

        let running = wait_for_snapshot(
            &ctx,
            root.path(),
            storage.path(),
            session_id,
            &task_id,
            |snapshot| snapshot.info.status == BgTaskStatus::Running,
        );
        assert_eq!(running.info.status, BgTaskStatus::Running);

        wait_for_snapshot(
            &ctx,
            root.path(),
            storage.path(),
            session_id,
            &task_id,
            |snapshot| snapshot.info.status.is_terminal(),
        );

        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let saw_completion = frames.lock().unwrap().iter().any(|frame| {
                matches!(
                    frame,
                    PushFrame::BashCompleted(completion)
                        if completion.task_id == task_id && completion.session_id == session_id
                )
            });
            if saw_completion {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for completion reminder for {task_id}"
            );
            thread::sleep(Duration::from_millis(25));
        }
    }

    #[test]
    fn tick_drains_runtime_events_and_polls_pending() {
        let root = TempDir::new().unwrap();
        let registry = make_runtime_registry(root.path());
        let drain_frames = Arc::new(AtomicUsize::new(0));
        let frames_for_sender = Arc::clone(&drain_frames);
        registry
            .current()
            .set_progress_sender(Some(Arc::new(Box::new(move |_| {
                frames_for_sender.fetch_add(1, Ordering::SeqCst);
            }))));
        let generation = registry.current().advance_configure_generation();
        registry
            .current()
            .configure_warnings_sender()
            .send((
                generation,
                ConfigureWarningsFrame {
                    frame_type: "configure_warnings",
                    session_id: Some("session-drain".to_string()),
                    project_root: root.path().display().to_string(),
                    warnings: Vec::new(),
                },
            ))
            .unwrap();

        let mut pending = PendingResponses::default();
        let poll_calls = Arc::new(AtomicUsize::new(0));
        let calls_for_poll = Arc::clone(&poll_calls);
        pending
            .register(PendingResponse::polling(
                "pending-drain".to_string(),
                "session-drain".to_string(),
                "read".to_string(),
                Box::new(move |_| {
                    calls_for_poll.fetch_add(1, Ordering::SeqCst);
                    None
                }),
            ))
            .unwrap_or_else(|_| panic!("pending request id must be unique"));
        let mut writer = Vec::new();

        assert_eq!(
            drain_runtime_events_and_write_pending_to_writer(&registry, &mut pending, &mut writer)
                .unwrap(),
            0
        );
        assert_eq!(drain_frames.load(Ordering::SeqCst), 1);
        assert_eq!(poll_calls.load(Ordering::SeqCst), 2);
        assert!(writer.is_empty());
        assert!(!pending.is_empty());
    }

    #[test]
    fn tick_flushes_ready_pending_before_runtime_maintenance() {
        let root = TempDir::new().unwrap();
        let registry = make_runtime_registry(root.path());
        let events = Arc::new(Mutex::new(Vec::new()));
        let events_for_drain = Arc::clone(&events);
        registry
            .current()
            .set_progress_sender(Some(Arc::new(Box::new(move |_| {
                events_for_drain.lock().unwrap().push("drain");
            }))));
        let generation = registry.current().advance_configure_generation();
        registry
            .current()
            .configure_warnings_sender()
            .send((
                generation,
                ConfigureWarningsFrame {
                    frame_type: "configure_warnings",
                    session_id: Some("session-order".to_string()),
                    project_root: root.path().display().to_string(),
                    warnings: Vec::new(),
                },
            ))
            .unwrap();

        let events_for_pending = Arc::clone(&events);
        let mut pending = PendingResponses::default();
        pending
            .register(PendingResponse::polling(
                "pending-order".to_string(),
                "session-order".to_string(),
                "bash".to_string(),
                Box::new(move |_| {
                    events_for_pending.lock().unwrap().push("pending");
                    Some(Response::success("pending-order", serde_json::json!({})))
                }),
            ))
            .unwrap_or_else(|_| panic!("pending request id must be unique"));
        let mut writer = Vec::new();

        assert_eq!(
            drain_runtime_events_and_write_pending_to_writer(&registry, &mut pending, &mut writer)
                .unwrap(),
            1
        );
        assert_eq!(*events.lock().unwrap(), ["pending", "drain"]);
        assert_eq!(line_values(&writer).len(), 1);
        assert!(pending.is_empty());
    }

    #[test]
    fn long_pending_response_is_polled_each_tick_without_writing_until_ready() {
        let root = TempDir::new().unwrap();
        let ctx = make_ctx_with_root(root.path());
        let mut pending = PendingResponses::default();
        let poll_calls = Arc::new(AtomicUsize::new(0));
        let calls_for_poll = Arc::clone(&poll_calls);
        pending
            .register(PendingResponse::polling(
                "pending-long".to_string(),
                "session-long".to_string(),
                "read".to_string(),
                Box::new(move |_| {
                    let next = calls_for_poll.fetch_add(1, Ordering::SeqCst) + 1;
                    if next <= 50 {
                        None
                    } else {
                        Some(Response::success(
                            "pending-long",
                            serde_json::json!({"ready_after_ticks": next}),
                        ))
                    }
                }),
            ))
            .unwrap_or_else(|_| panic!("pending request id must be unique"));
        let mut writer = Vec::new();

        for expected_calls in 1..=50 {
            assert_eq!(
                write_ready_pending_to_writer(&ctx, &mut pending, &mut writer).unwrap(),
                0
            );
            assert!(writer.is_empty());
            assert_eq!(poll_calls.load(Ordering::SeqCst), expected_calls);
        }

        assert_eq!(
            write_ready_pending_to_writer(&ctx, &mut pending, &mut writer).unwrap(),
            1
        );
        let values = line_values(&writer);
        assert_eq!(values.len(), 1);
        assert_eq!(values[0]["id"], "pending-long");
        assert_eq!(values[0]["ready_after_ticks"], 51);
        assert!(pending.is_empty());
    }

    #[test]
    fn multiple_pending_responses_resolve_independently() {
        let root = TempDir::new().unwrap();
        let ctx = make_ctx_with_root(root.path());
        let second_ready = Arc::new(AtomicBool::new(false));
        let second_ready_for_poll = Arc::clone(&second_ready);
        let mut pending = PendingResponses::default();
        pending
            .register(PendingResponse::polling(
                "pending-ready".to_string(),
                "session-multi".to_string(),
                "read".to_string(),
                Box::new(|_| {
                    Some(Response::success(
                        "pending-ready",
                        serde_json::json!({"which": "ready"}),
                    ))
                }),
            ))
            .unwrap_or_else(|_| panic!("pending request id must be unique"));
        pending
            .register(PendingResponse::polling(
                "pending-later".to_string(),
                "session-multi".to_string(),
                "read".to_string(),
                Box::new(move |_| {
                    if second_ready_for_poll.load(Ordering::SeqCst) {
                        Some(Response::success(
                            "pending-later",
                            serde_json::json!({"which": "later"}),
                        ))
                    } else {
                        None
                    }
                }),
            ))
            .unwrap_or_else(|_| panic!("pending request id must be unique"));
        let mut writer = Vec::new();

        assert_eq!(
            write_ready_pending_to_writer(&ctx, &mut pending, &mut writer).unwrap(),
            1
        );
        let values = line_values(&writer);
        assert_eq!(values.len(), 1);
        assert_eq!(values[0]["id"], "pending-ready");
        assert!(!pending.is_empty());

        second_ready.store(true, Ordering::SeqCst);
        assert_eq!(
            write_ready_pending_to_writer(&ctx, &mut pending, &mut writer).unwrap(),
            1
        );
        let values = line_values(&writer);
        assert_eq!(values.len(), 2);
        assert_eq!(values[1]["id"], "pending-later");
        assert!(pending.is_empty());
    }

    #[test]
    fn shutdown_drops_pending_without_polling_or_writing() {
        let root = TempDir::new().unwrap();
        let ctx = make_ctx_with_root(root.path());
        let poll_calls = Arc::new(AtomicUsize::new(0));
        let calls_for_poll = Arc::clone(&poll_calls);
        let mut pending = PendingResponses::default();
        pending
            .register(PendingResponse::polling(
                "pending-shutdown".to_string(),
                "session-shutdown".to_string(),
                "read".to_string(),
                Box::new(move |_| {
                    calls_for_poll.fetch_add(1, Ordering::SeqCst);
                    Some(Response::success(
                        "pending-shutdown",
                        serde_json::json!({"should_not_write": true}),
                    ))
                }),
            ))
            .unwrap_or_else(|_| panic!("pending request id must be unique"));
        let mut writer = Vec::new();

        pending.drain_on_shutdown();
        assert!(pending.is_empty());
        assert_eq!(poll_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            write_ready_pending_to_writer(&ctx, &mut pending, &mut writer).unwrap(),
            0
        );
        assert!(writer.is_empty());
        assert_eq!(poll_calls.load(Ordering::SeqCst), 0);
    }
}

#[cfg(test)]
mod deferred_semantic_search_tests {
    use super::{
        attach_command_for_request, deferred_tool_call_name, dispatch, dispatch_outcome,
        handle_cancel_request, wait_for_semantic_index_before_search,
        write_ready_pending_to_writer,
    };
    use aft::config::{Config, SemanticBackend, SemanticBackendConfig};
    use aft::context::{AppContext, SemanticIndexStatus};
    use aft::parser::TreeSitterProvider;
    use aft::protocol::RawRequest;
    use aft::response_finalize::{finalize_response, DispatchOutcome, PendingResponses};
    use aft::semantic_index::SemanticIndex;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::Path;
    use std::sync::mpsc;
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    struct SemanticReadyWaitEnv;

    impl Drop for SemanticReadyWaitEnv {
        fn drop(&mut self) {
            std::env::remove_var("AFT_WAIT_FOR_SEMANTIC_READY");
            std::env::remove_var("AFT_WAIT_FOR_SEMANTIC_READY_MS");
        }
    }

    fn request(id: &str, command: &str, params: serde_json::Value) -> RawRequest {
        RawRequest {
            id: id.to_string(),
            command: command.to_string(),
            lsp_hints: None,
            session_id: Some("standalone-search-test".to_string()),
            params,
        }
    }

    fn slow_search_request(id: &str) -> RawRequest {
        request(
            id,
            "semantic_search",
            serde_json::json!({
                "query": "where does standalone search cancellation stop a remote request"
            }),
        )
    }

    fn semantic_context(root: &Path, base_url: String) -> Arc<AppContext> {
        let ctx = Arc::new(
            AppContext::new(
                Box::new(TreeSitterProvider::new()),
                crate::context_storage::isolate(Config {
                    project_root: Some(root.to_path_buf()),
                    indexes: aft::config::IndexesConfig {
                        trigram: false,
                        semantic: true,
                        callgraph: true,
                    },
                    semantic: SemanticBackendConfig {
                        backend: SemanticBackend::OpenAiCompatible,
                        model: "test-embedding".to_string(),
                        base_url: Some(base_url),
                        base_url_template: None,
                        api_key: None,
                        query_timeout_ms: 3_000,
                        ..SemanticBackendConfig::default()
                    },
                    ..Config::default()
                }),
            )
            .with_test_checkpoint_store(),
        );
        *ctx.semantic_index_status()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = SemanticIndexStatus::ready();
        *ctx.semantic_index()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(SemanticIndex::new(root.to_path_buf(), 3));
        ctx
    }

    fn start_slow_embedding_server(
        response_delay: Duration,
    ) -> (String, mpsc::Receiver<()>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind slow embedding server");
        let addr = listener
            .local_addr()
            .expect("slow embedding server address");
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept embedding request");
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request);
            started_tx.send(()).expect("signal embedding request start");
            thread::sleep(response_delay);
            let body = r#"{"data":[{"embedding":[0.1,0.2,0.3],"index":0}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
        });
        (format!("http://{addr}"), started_rx, handle)
    }

    /// Embedding server that holds its reply until the test releases it, so a
    /// test can observe what happens while a query embedding is in flight
    /// without racing a timer.
    fn start_gated_embedding_server() -> (
        String,
        mpsc::Receiver<()>,
        mpsc::SyncSender<()>,
        thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind gated embedding server");
        let addr = listener
            .local_addr()
            .expect("gated embedding server address");
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept embedding request");
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request);
            started_tx.send(()).expect("signal embedding request start");
            let _ = release_rx.recv();
            let body = r#"{"data":[{"embedding":[0.1,0.2,0.3],"index":0}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
        });
        (format!("http://{addr}"), started_rx, release_tx, handle)
    }

    fn register_deferred(outcome: DispatchOutcome) -> PendingResponses {
        let mut pending = PendingResponses::default();
        match outcome {
            DispatchOutcome::Deferred(response) => pending
                .register(response)
                .unwrap_or_else(|_| panic!("pending request id must be unique")),
            DispatchOutcome::Immediate(response) => {
                panic!("semantic search must be deferred, got {response:?}")
            }
        }
        pending
    }

    fn wait_for_response(
        ctx: &AppContext,
        pending: &mut PendingResponses,
    ) -> aft::protocol::Response {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(response) = pending.poll_ready(ctx).into_iter().next() {
                return response.response;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for deferred search"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn deferred_search_keeps_sibling_status_latency_bounded() {
        const EMBED_DELAY: Duration = Duration::from_millis(650);
        let root = tempfile::tempdir().expect("create search project");

        let (inline_url, _inline_started, inline_server) = start_slow_embedding_server(EMBED_DELAY);
        let inline_ctx = semantic_context(root.path(), inline_url);
        let inline_started_at = Instant::now();
        let inline_response = dispatch(slow_search_request("inline-search"), &inline_ctx);
        assert!(inline_response.success);
        let inline_status = dispatch(
            request("inline-status", "status", serde_json::json!({})),
            &inline_ctx,
        );
        let inline_sibling_latency = inline_started_at.elapsed();
        assert!(inline_status.success);
        inline_server.join().expect("inline embedding server joins");

        let (deferred_url, deferred_started, release_embedding, deferred_server) =
            start_gated_embedding_server();
        let deferred_ctx = semantic_context(root.path(), deferred_url);
        let mut pending = register_deferred(dispatch_outcome(
            slow_search_request("deferred-search"),
            &deferred_ctx,
        ));
        deferred_started
            .recv_timeout(Duration::from_secs(10))
            .expect("deferred query embedding starts");
        // The embedding server holds its reply until released below, so the
        // query embedding is provably still in flight while status runs. If
        // status waited behind it, status could only return after the query
        // timeout gave up on the embedding, and by then the deferred search
        // would have resolved, which the poll below would see.
        let deferred_status = dispatch(
            request("deferred-status", "status", serde_json::json!({})),
            &deferred_ctx,
        );
        assert!(deferred_status.success);
        assert!(
            pending.poll_ready(&deferred_ctx).is_empty(),
            "status must not wait behind the deferred query embedding"
        );

        eprintln!(
            "standalone sibling status latency: inline={}ms",
            inline_sibling_latency.as_millis(),
        );
        assert!(
            inline_sibling_latency >= Duration::from_millis(500),
            "inline control must include the slow query embedding"
        );

        release_embedding
            .send(())
            .expect("release the held query embedding");
        let response = wait_for_response(&deferred_ctx, &mut pending);
        assert!(response.success);
        deferred_server
            .join()
            .expect("deferred embedding server joins");
    }

    #[test]
    fn cancel_request_stops_deferred_query_embedding_and_resolves_cancelled() {
        let root = tempfile::tempdir().expect("create search project");
        let (base_url, started, server) = start_slow_embedding_server(Duration::from_millis(1_000));
        let ctx = semantic_context(root.path(), base_url);
        let mut pending = register_deferred(dispatch_outcome(
            slow_search_request("cancelled-search"),
            &ctx,
        ));
        started
            .recv_timeout(Duration::from_secs(30))
            .expect("query embedding starts");

        let cancel_started_at = Instant::now();
        let cancel = handle_cancel_request(
            &request(
                "cancel-command",
                "cancel_request",
                serde_json::json!({"params": {"id": "cancelled-search"}}),
            ),
            &mut pending,
        );
        assert!(cancel.success);
        assert_eq!(cancel.data["cancelled"], true);
        let response = wait_for_response(&ctx, &mut pending);
        let cancel_latency = cancel_started_at.elapsed();
        assert_eq!(response.id, "cancelled-search");
        assert!(!response.success);
        assert_eq!(response.data["code"], "request_cancelled");
        assert!(
            cancel_latency < Duration::from_millis(300),
            "cancellation must wake the query-embedding wait, not wait for the remote response"
        );
        server.join().expect("cancel embedding server joins");
    }

    #[test]
    fn semantic_ready_harness_wait_wakes_on_cancellation() {
        let _env_guard = super::test_env::process_env_lock();
        std::env::set_var("AFT_WAIT_FOR_SEMANTIC_READY", "1");
        std::env::set_var("AFT_WAIT_FOR_SEMANTIC_READY_MS", "5000");
        let _wait_env = SemanticReadyWaitEnv;
        let root = tempfile::tempdir().expect("create search project");
        let ctx = Arc::new(
            AppContext::new(
                Box::new(TreeSitterProvider::new()),
                crate::context_storage::isolate(Config {
                    project_root: Some(root.path().to_path_buf()),
                    indexes: aft::config::IndexesConfig {
                        trigram: false,
                        semantic: true,
                        callgraph: true,
                    },
                    ..Config::default()
                }),
            )
            .with_test_checkpoint_store(),
        );
        *ctx.semantic_index_status()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = SemanticIndexStatus::Building {
            stage: "test_wait".to_string(),
            files: None,
            entries_done: None,
            entries_total: None,
        };
        let cancellation = aft::executor::JobCancellation::new();
        let worker_cancellation = cancellation.clone();
        let worker_ctx = Arc::clone(&ctx);
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (response_tx, response_rx) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            let _installed = aft::executor::install_job_cancellation(worker_cancellation);
            started_tx.send(()).expect("signal semantic wait start");
            let response = wait_for_semantic_index_before_search(
                &slow_search_request("cancelled-ready-wait"),
                &worker_ctx,
            )
            .expect("cancelled wait returns a response");
            response_tx
                .send(response)
                .expect("send cancelled wait response");
        });
        started_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("semantic-ready wait starts");
        thread::sleep(Duration::from_millis(20));
        cancellation.request_cancel();
        let response = response_rx
            .recv_timeout(Duration::from_millis(300))
            .expect("cancellation wakes semantic-ready wait");
        assert_eq!(response.data["code"], "request_cancelled");
        worker.join().expect("semantic-ready waiter joins");
    }

    #[test]
    fn every_bare_deferred_route_has_a_deferred_tool_call_wrapper() {
        for name in [
            "search",
            "grep",
            "inspect",
            "read",
            "bash",
            "powershell",
            "lsp_hover",
            "lsp_goto_definition",
            "lsp_find_references",
            "lsp_prepare_rename",
        ] {
            let req = request(
                "deferred-route-audit",
                "tool_call",
                serde_json::json!({"name": name, "arguments": {}}),
            );
            assert_eq!(
                deferred_tool_call_name(&req),
                Some(name),
                "bare deferred route {name} must defer its tool_call wrapper"
            );
        }

        let prefixed = request(
            "prefixed-inspect-route",
            "tool_call",
            serde_json::json!({"name": "aft_inspect", "arguments": {}}),
        );
        assert_eq!(deferred_tool_call_name(&prefixed), Some("aft_inspect"));
    }

    #[test]
    fn deferred_grep_preserves_bytes_and_admission_order_without_blocking_status() {
        for name in ["grep", "tool_call", "aft_grep"] {
            let root = tempfile::tempdir().expect("create grep project");
            let file = root.path().join("fixture.txt");
            std::fs::write(&file, "before\n").unwrap();
            let ctx = Arc::new(
                AppContext::new(
                    Box::new(TreeSitterProvider::new()),
                    crate::context_storage::isolate(Config {
                        project_root: Some(root.path().to_path_buf()),
                        ..Config::default()
                    }),
                )
                .with_test_checkpoint_store(),
            );
            // An inline edit completes before the following grep is admitted.
            let edited = dispatch(
                request(
                    "preceding-edit",
                    "write",
                    serde_json::json!({"file": file, "content": "after\n"}),
                ),
                &ctx,
            );
            assert!(edited.success, "{edited:?}");
            let args = serde_json::json!({"path": file, "pattern": "after"});
            let make_request = || {
                if name == "grep" {
                    request("parity-grep", "grep", args.clone())
                } else {
                    request(
                        "parity-grep",
                        "tool_call",
                        serde_json::json!({
                            "name": if name == "tool_call" { "grep" } else { name },
                            "arguments": args
                        }),
                    )
                }
            };
            aft::commands::tool_call::register_dispatch(dispatch);
            let mut expected = dispatch(make_request(), &ctx);
            assert_eq!(expected.success, name != "aft_grep", "{expected:?}");
            let (entered_tx, entered_rx) = mpsc::sync_channel(1);
            let (release_tx, release_rx) = mpsc::sync_channel(1);
            super::DEFERRED_DISPATCH_PROBE.with(|probe| {
                *probe.borrow_mut() = Some(Box::new(move |ctx| {
                    entered_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(30)).unwrap();
                    assert_eq!(
                        ctx.config().file_access.outside_project,
                        aft_base::config::OutsideProject::Ask
                    );
                }));
            });
            let mut pending = register_deferred(dispatch_outcome(make_request(), &ctx));
            entered_rx.recv_timeout(Duration::from_secs(30)).unwrap();
            let started = Instant::now();
            let status = dispatch_outcome(
                request("sibling-status", "status", serde_json::json!({})),
                &ctx,
            );
            assert!(matches!(status, DispatchOutcome::Immediate(response) if response.success));
            assert!(pending.poll_ready(&ctx).is_empty());
            eprintln!("deferred {name} sibling status: {:?}", started.elapsed());
            // A later configuration publication must not change this grep's pin.
            ctx.update_config(|config| {
                config.file_access.outside_project = aft_base::config::OutsideProject::Refuse
            });
            release_tx.send(()).unwrap();
            let mut actual = wait_for_response(&ctx, &mut pending);
            // Native grep includes elapsed time; tool_call returns rendered text.
            expected.data.as_object_mut().unwrap().remove("search_ms");
            actual.data.as_object_mut().unwrap().remove("search_ms");
            assert_eq!(
                serde_json::to_vec(&actual).unwrap(),
                serde_json::to_vec(&expected).unwrap()
            );
            assert_eq!(
                ctx.config().file_access.outside_project,
                aft_base::config::OutsideProject::Refuse
            );
        }
    }

    #[test]
    fn deferred_tool_call_search_preserves_inline_response_bytes() {
        let root = tempfile::tempdir().expect("create search project");
        std::fs::write(
            root.path().join("fixture.rs"),
            "fn parity_needle() -> usize { 4 }\n",
        )
        .expect("write parity fixture");
        let make_ctx = || {
            Arc::new(
                AppContext::new(
                    Box::new(TreeSitterProvider::new()),
                    crate::context_storage::isolate(Config {
                        project_root: Some(root.path().to_path_buf()),
                        ..Config::default()
                    }),
                )
                .with_test_checkpoint_store(),
            )
        };
        let make_request = || {
            request(
                "parity-search",
                "tool_call",
                serde_json::json!({
                    "name": "search",
                    "arguments": {"query": "parity_needle.*"}
                }),
            )
        };

        aft::commands::tool_call::register_dispatch(dispatch);
        let inline_ctx = make_ctx();
        let inline_request = make_request();
        let inline_attach = attach_command_for_request(&inline_request);
        let mut inline_response = dispatch(inline_request, &inline_ctx);
        finalize_response(
            &mut inline_response,
            &inline_ctx,
            "standalone-search-test",
            &inline_attach,
        );
        let mut inline_bytes = Vec::new();
        super::write_response_to_writer(&mut inline_bytes, &inline_response)
            .expect("serialize inline response");

        let deferred_ctx = make_ctx();
        let mut pending = register_deferred(dispatch_outcome(make_request(), &deferred_ctx));
        let mut deferred_bytes = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if write_ready_pending_to_writer(&deferred_ctx, &mut pending, &mut deferred_bytes)
                .expect("serialize deferred response")
                == 1
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for deferred parity response"
            );
            thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(deferred_bytes, inline_bytes);
    }

    #[test]
    fn deferred_tool_call_inspect_preserves_inline_response_bytes() {
        let root = tempfile::tempdir().expect("create inspect project");
        std::fs::write(root.path().join("fixture.rs"), "fn inspect_parity() {}\n")
            .expect("write parity fixture");
        let make_ctx = || {
            Arc::new(
                AppContext::new(
                    Box::new(TreeSitterProvider::new()),
                    crate::context_storage::isolate(Config {
                        project_root: Some(root.path().to_path_buf()),
                        ..Config::default()
                    }),
                )
                .with_test_checkpoint_store(),
            )
        };
        let make_request = || {
            request(
                "parity-inspect",
                "tool_call",
                serde_json::json!({
                    "name": "aft_inspect",
                    "arguments": {"sections": ["todos"], "scope": "fixture.rs"}
                }),
            )
        };

        aft::commands::tool_call::register_dispatch(dispatch);
        let inline_ctx = make_ctx();
        let inline_request = make_request();
        let inline_attach = attach_command_for_request(&inline_request);
        let mut inline_response = dispatch(inline_request, &inline_ctx);
        finalize_response(
            &mut inline_response,
            &inline_ctx,
            "standalone-inspect-test",
            &inline_attach,
        );
        let mut inline_bytes = Vec::new();
        super::write_response_to_writer(&mut inline_bytes, &inline_response)
            .expect("serialize inline response");

        let deferred_ctx = make_ctx();
        let mut pending = register_deferred(dispatch_outcome(make_request(), &deferred_ctx));
        let mut deferred_bytes = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if write_ready_pending_to_writer(&deferred_ctx, &mut pending, &mut deferred_bytes)
                .expect("serialize deferred response")
                == 1
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for deferred inspect parity response"
            );
            thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(deferred_bytes, inline_bytes);
    }

    /// Install a fast `tsc` stub that reports one TS2322 error for `target`.
    #[cfg(unix)]
    fn install_fast_tsc_stub(root: &Path, target: &Path) {
        let bin_dir = root.join("node_modules").join(".bin");
        std::fs::create_dir_all(&bin_dir).expect("create stub bin dir");
        let stub = bin_dir.join("tsc");
        crate::executable_cache::write_executable(
            &stub,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'Version 5.0.0'; exit 0; fi\nprintf '%s(1,7): error TS2322: Type string is not assignable to type number.\\n' '{}'\nexit 2\n",
                target.display()
            )
            .as_bytes(),
        )
        .expect("write tsc stub");
        // Pay first-exec cost (macOS assessment) outside the checker timeout.
        let _ = std::process::Command::new(&stub)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .status();
    }

    /// An edit whose type checker runs off the request thread must produce the
    /// same response bytes as the inline edit it replaces.
    #[cfg(unix)]
    #[test]
    fn offloaded_validation_preserves_inline_edit_response_bytes() {
        let root = tempfile::tempdir().expect("create validation project");
        std::fs::write(root.path().join("tsconfig.json"), "{}\n").expect("write tsconfig");
        let target = root.path().join("parity.ts");
        install_fast_tsc_stub(root.path(), &target);
        let make_ctx = || {
            let mut config = Config {
                project_root: Some(root.path().to_path_buf()),
                validate_on_edit: Some("full".to_string()),
                ..Config::default()
            };
            config
                .checker
                .insert("typescript".to_string(), "tsc".to_string());
            Arc::new(
                AppContext::new(
                    Box::new(TreeSitterProvider::new()),
                    crate::context_storage::isolate(config),
                )
                .with_test_checkpoint_store(),
            )
        };
        let make_request = || {
            request(
                "parity-write",
                "write",
                serde_json::json!({
                    "file": target.display().to_string(),
                    "content": "const x: number = \"oops\";\n",
                }),
            )
        };

        let inline_ctx = make_ctx();
        let inline_request = make_request();
        let inline_attach = attach_command_for_request(&inline_request);
        let mut inline_response = dispatch(inline_request, &inline_ctx);
        finalize_response(
            &mut inline_response,
            &inline_ctx,
            "standalone-search-test",
            &inline_attach,
        );
        assert_eq!(
            inline_response.data["validation_errors"]
                .as_array()
                .map(Vec::len),
            Some(1),
            "inline control must run the checker: {inline_response:?}"
        );
        let mut inline_bytes = Vec::new();
        super::write_response_to_writer(&mut inline_bytes, &inline_response)
            .expect("serialize inline response");

        std::fs::remove_file(&target).expect("reset parity target");
        let deferred_ctx = make_ctx();
        let mut pending = register_deferred(dispatch_outcome(make_request(), &deferred_ctx));
        let mut deferred_bytes = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if write_ready_pending_to_writer(&deferred_ctx, &mut pending, &mut deferred_bytes)
                .expect("serialize deferred response")
                == 1
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for offloaded edit response"
            );
            thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(
            String::from_utf8_lossy(&deferred_bytes),
            String::from_utf8_lossy(&inline_bytes)
        );
    }

    #[test]
    fn only_validating_mutations_offload_the_checker() {
        let full = Arc::new(
            AppContext::new(
                Box::new(TreeSitterProvider::new()),
                crate::context_storage::isolate(Config {
                    validate_on_edit: Some("full".to_string()),
                    ..Config::default()
                }),
            )
            .with_test_checkpoint_store(),
        );
        let off = Arc::new(
            AppContext::new(
                Box::new(TreeSitterProvider::new()),
                crate::context_storage::isolate(Config::default()),
            )
            .with_test_checkpoint_store(),
        );
        let edit_tool = request(
            "t",
            "tool_call",
            serde_json::json!({"name": "edit", "arguments": {}}),
        );
        let prefixed_tool = request(
            "t",
            "tool_call",
            serde_json::json!({"name": "aft_edit", "arguments": {}}),
        );
        let outline_tool = request(
            "t",
            "tool_call",
            serde_json::json!({"name": "outline", "arguments": {}}),
        );
        let param_full = request(
            "t",
            "tool_call",
            serde_json::json!({"name": "write", "arguments": {"validate": "full"}}),
        );
        assert!(super::offloads_full_validation(&edit_tool, &full));
        assert!(super::offloads_full_validation(&prefixed_tool, &full));
        for name in [
            "patch",
            "apply_patch",
            "aft_patch",
            "aft_apply_patch",
            "edit_match",
        ] {
            let tool = request(
                "t",
                "tool_call",
                serde_json::json!({"name": name, "arguments": {}}),
            );
            assert!(super::offloads_full_validation(&tool, &full), "{name}");
        }
        assert!(super::offloads_full_validation(
            &request("t", "edit_match", serde_json::json!({})),
            &full
        ));
        assert!(!super::offloads_full_validation(&outline_tool, &full));
        assert!(!super::offloads_full_validation(
            &request("t", "status", serde_json::json!({})),
            &full
        ));
        assert!(!super::offloads_full_validation(&edit_tool, &off));
        assert!(super::offloads_full_validation(&param_full, &off));
    }
}

#[cfg(test)]
mod signal_handler_tests {
    use super::{signal_bg_registries, App, AppContext, Config, RuntimeRegistry};
    use std::sync::Arc;

    #[test]
    fn signal_bg_registry_collection_includes_standalone_actor() {
        let app = App::default_shared();
        let ctx = Arc::new(
            AppContext::from_app(
                Arc::clone(&app),
                crate::context_storage::isolate(Config::default()),
            )
            .with_test_checkpoint_store(),
        );
        let storage = ctx
            .config()
            .storage_dir
            .clone()
            .expect("binary fixture storage is explicit");
        assert!(storage.is_dir(), "binary fixture storage remains alive");
        let registry = RuntimeRegistry::standalone(app, ctx);

        assert_eq!(signal_bg_registries(&registry).len(), 1);
    }
}

#[cfg(test)]
mod graceful_shutdown_search_index_tests {}

#[cfg(test)]
mod watcher_filter_tests {
    use super::{dispatch, dispatch_panic_response, write_push_frame_or_request_shutdown};
    use aft::config::{BackupConfig, Config};
    use aft::context::{
        AppContext, SemanticIndexStatus, SemanticRefreshEvent, SemanticRefreshRequest,
        SemanticRefreshWorkerSlot,
    };

    use aft::lsp::diagnostics::{DiagnosticSeverity, StoredDiagnostic};
    use aft::lsp::registry::ServerKind;
    use aft::lsp::roots::ServerKey;
    use aft::parser::TreeSitterProvider;
    use aft::protocol::{ConfigureWarningsFrame, PushFrame, RawRequest, Response};
    use aft::response_finalize::finalize_response;
    use aft::runtime_drain::{
        drain_watcher_events_bounded, record_semantic_refresh_transient_failure,
        schedule_semantic_refresh_retry, semantic_refresh_circuit_is_open,
        semantic_refresh_probe_is_scheduled_for_test,
        semantic_refresh_transient_failure_count_for_test, watcher_path_is_callgraph_indexed,
        BREAKER_TRIP_THRESHOLD, MAX_RETRY_ATTEMPTS, WATCHER_PATH_DRAIN_BATCH_CAP,
    };

    /// Apply every queued watcher event. One drain call applies a single slice
    /// with a 250 ms budget, so on a slow runner it can stop before the later
    /// index phases; production finishes the rest on later turns.
    fn drain_watcher_events(ctx: &AppContext) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while drain_watcher_events_bounded(ctx, WATCHER_PATH_DRAIN_BATCH_CAP).has_more {
            assert!(
                std::time::Instant::now() < deadline,
                "watcher drain never finished"
            );
        }
    }
    use aft::semantic_index::SemanticIndex;
    use aft::watcher_filter::{
        watcher_event_invalidates, FilteredWatcherPaths, WatcherDispatchEvent, WatcherFilterConfig,
    };
    use notify::event::{
        AccessKind, AccessMode, CreateKind, DataChange, MetadataKind, ModifyKind, RemoveKind,
        RenameMode,
    };
    use notify::EventKind;

    use tempfile::TempDir;

    /// Wait budget for an async dispatch (semantic-refresh request / status
    /// frame) the worker produces on a freshly-spawned thread. The dispatch
    /// thread does `spawn -> sleep(backoff) -> send`, so under CI load the
    /// spawn-plus-wakeup latency can briefly exceed a tight budget. The wait
    /// returns the instant the value arrives, so this is zero-cost on the happy
    /// path. Negative waits (asserting absence) must stay short and are NOT
    /// this const.
    const RECV_DISPATCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

    fn make_ctx_with_root(root: &std::path::Path) -> AppContext {
        AppContext::new(
            Box::new(TreeSitterProvider::new()),
            crate::context_storage::isolate(Config {
                project_root: Some(root.to_path_buf()),
                ..Config::default()
            }),
        )
        .with_test_checkpoint_store()
    }

    fn install_watcher_rx(ctx: &AppContext) -> crossbeam_channel::Sender<WatcherDispatchEvent> {
        let (tx, rx) = crossbeam_channel::unbounded();
        *ctx.watcher_rx().lock() = Some(rx);
        tx
    }

    fn watcher_paths_event(path: std::path::PathBuf) -> WatcherDispatchEvent {
        WatcherDispatchEvent::Paths(vec![path])
    }

    fn filter_watcher_raw_paths<I>(ctx: &AppContext, raw_paths: I) -> FilteredWatcherPaths
    where
        I: IntoIterator<Item = std::path::PathBuf>,
    {
        let root = ctx
            .canonical_cache_root_opt()
            .or_else(|| ctx.config().project_root.clone())
            .expect("test context has project root");
        let root = std::fs::canonicalize(&root).unwrap_or(root);
        let config = WatcherFilterConfig::new(root, ctx.git_common_dir());
        aft::watcher_filter::filter_watcher_raw_paths_for_test(
            &config,
            &ctx.shared_gitignore(),
            raw_paths,
        )
    }

    // The callgraph store indexes every detected language (not just the trigram
    // SOURCE_EXTENSIONS set), so its watcher refresh must too — otherwise edits
    // to Java/C/C++/C#/Kotlin/Ruby/… serve stale call results until full rebuild.
    #[test]
    fn callgraph_watcher_gate_covers_all_indexed_languages() {
        use std::path::Path;
        for ok in [
            "Foo.java",
            "x.cpp",
            "kernel.cu",
            "shader.metal",
            "y.c",
            "Svc.cs",
            "m.kt",
            "a.rb",
            "z.php",
            "s.scala",
            "C.sol",
            "app.ts",
            "main.rs",
            "h.go",
            "p.py",
            "config.toml",
        ] {
            assert!(
                watcher_path_is_callgraph_indexed(Path::new(ok)),
                "{ok} should be callgraph-indexed"
            );
        }
        // Genuinely-undetected extensions (detect_language → None). Note md/json/
        // yaml/toml ARE detected (the store walks them at cold-build), so matching
        // cold-build means they refresh too — refresh coverage == index coverage.
        for skip in ["notes.txt", "image.png", "Cargo.lock", "data.csv"] {
            assert!(
                !watcher_path_is_callgraph_indexed(Path::new(skip)),
                "{skip} should not be callgraph-indexed"
            );
        }
    }

    fn install_semantic_refresh_channels(
        ctx: &AppContext,
    ) -> (
        crossbeam_channel::Receiver<SemanticRefreshRequest>,
        crossbeam_channel::Sender<SemanticRefreshEvent>,
    ) {
        let (request_tx, request_rx) = crossbeam_channel::unbounded();
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        let worker_slot: SemanticRefreshWorkerSlot =
            std::sync::Arc::new(std::sync::Mutex::new(None));
        ctx.install_semantic_refresh_worker(request_tx, event_rx, worker_slot);
        (request_rx, event_tx)
    }

    fn transient_embedding_error() -> String {
        format!(
            "{}backend unavailable",
            aft::semantic_index::TRANSIENT_EMBEDDING_MARKER
        )
    }

    fn recv_files_request(
        request_rx: &crossbeam_channel::Receiver<SemanticRefreshRequest>,
    ) -> Vec<std::path::PathBuf> {
        match request_rx
            .recv_timeout(RECV_DISPATCH_TIMEOUT)
            .expect("semantic refresh request")
        {
            SemanticRefreshRequest::Files { paths } => paths,
            SemanticRefreshRequest::Corpus => panic!("unexpected corpus refresh"),
        }
    }

    fn status_frame_rx(ctx: &AppContext) -> std::sync::mpsc::Receiver<PushFrame> {
        let (tx, rx) = std::sync::mpsc::channel();
        ctx.set_progress_sender(Some(std::sync::Arc::new(Box::new(move |frame| {
            let _ = tx.send(frame);
        }))));
        rx
    }

    fn recv_status_changed(rx: &std::sync::mpsc::Receiver<PushFrame>) -> serde_json::Value {
        match rx
            .recv_timeout(RECV_DISPATCH_TIMEOUT)
            .expect("status_changed frame")
        {
            PushFrame::StatusChanged(frame) => frame.snapshot,
            other => panic!("unexpected frame: {other:?}"),
        }
    }

    fn err_diag(file: &std::path::Path) -> StoredDiagnostic {
        StoredDiagnostic {
            file: file.to_path_buf(),
            line: 1,
            column: 1,
            end_line: 1,
            end_column: 2,
            severity: DiagnosticSeverity::Error,
            message: "boom".into(),
            code: None,
            source: None,
        }
    }

    /// Shared serialization lock for tests that override the process-global
    /// semantic retry-backoff environment variable. The semantic breaker itself
    /// is per-AppContext; only the test seam remains process-global.
    fn semantic_breaker_test_lock() -> &'static std::sync::Mutex<()> {
        use std::sync::{Mutex, OnceLock};
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    fn with_semantic_retry_backoff_ms<R>(ms: u64, f: impl FnOnce() -> R) -> R {
        let _guard = semantic_breaker_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let previous = std::env::var_os("AFT_SEMANTIC_RETRY_BACKOFF_MS");
        unsafe {
            std::env::set_var("AFT_SEMANTIC_RETRY_BACKOFF_MS", ms.to_string());
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        unsafe {
            match previous {
                Some(value) => std::env::set_var("AFT_SEMANTIC_RETRY_BACKOFF_MS", value),
                None => std::env::remove_var("AFT_SEMANTIC_RETRY_BACKOFF_MS"),
            }
        }
        match result {
            Ok(value) => value,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    /// Run `f` with global git-ignore discovery neutralized.
    ///
    /// `rebuild_gitignore` loads git's global excludes via the `ignore`
    /// crate, which discovers them from TWO places: `core.excludesfile` in
    /// `$HOME/.gitconfig` (or `$XDG_CONFIG_HOME/git/config`), and the default
    /// `$XDG_CONFIG_HOME/git/ignore` / `$HOME/.config/git/ignore` locations.
    /// A developer machine commonly has one of these, so any "no project
    /// ignore → None" baseline is only deterministic when BOTH discovery
    /// roots point at an empty directory — neutralizing only
    /// `XDG_CONFIG_HOME` still finds a `~/.gitconfig` `core.excludesfile`.
    /// Serialized by the same process-local mutex used by search-cache tests:
    /// otherwise a cache written while HOME points here can be rejected when it
    /// is read after HOME is restored.
    fn with_neutralized_global_gitignore<R>(f: impl FnOnce() -> R) -> R {
        let _guard = super::global_gitignore_env_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = TempDir::new().unwrap();
        let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let prev_home = std::env::var_os("HOME");
        let prev_userprofile = std::env::var_os("USERPROFILE");
        // SAFETY: serialized by LOCK above; restored immediately after `f`.
        unsafe {
            std::env::set_var("XDG_CONFIG_HOME", tmp.path());
            std::env::set_var("HOME", tmp.path());
            std::env::set_var("USERPROFILE", tmp.path());
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        unsafe {
            match prev_xdg {
                Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
                None => std::env::remove_var("XDG_CONFIG_HOME"),
            }
            match prev_home {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
            match prev_userprofile {
                Some(v) => std::env::set_var("USERPROFILE", v),
                None => std::env::remove_var("USERPROFILE"),
            }
        }
        match result {
            Ok(r) => r,
            Err(p) => std::panic::resume_unwind(p),
        }
    }

    #[test]
    fn create_and_remove_invalidate() {
        assert!(watcher_event_invalidates(&EventKind::Create(
            CreateKind::File
        )));
        assert!(watcher_event_invalidates(&EventKind::Remove(
            RemoveKind::File
        )));
    }

    #[test]
    fn modify_data_invalidates() {
        // The "actual file write" case — must invalidate.
        assert!(watcher_event_invalidates(&EventKind::Modify(
            ModifyKind::Data(DataChange::Content)
        )));
        assert!(watcher_event_invalidates(&EventKind::Modify(
            ModifyKind::Data(DataChange::Any)
        )));
    }

    #[test]
    fn modify_name_rename_invalidates() {
        // Renames should invalidate the old path's cached state.
        assert!(watcher_event_invalidates(&EventKind::Modify(
            ModifyKind::Name(RenameMode::To)
        )));
        assert!(watcher_event_invalidates(&EventKind::Modify(
            ModifyKind::Name(RenameMode::From)
        )));
        assert!(watcher_event_invalidates(&EventKind::Modify(
            ModifyKind::Name(RenameMode::Both)
        )));
    }

    #[test]
    fn modify_metadata_writetime_invalidates() {
        // mtime change implies real content edit on every supported platform.
        assert!(watcher_event_invalidates(&EventKind::Modify(
            ModifyKind::Metadata(MetadataKind::WriteTime)
        )));
    }

    #[test]
    fn modify_metadata_any_or_other_invalidates() {
        // Catch-all "we can't tell what changed" — better to over-invalidate.
        assert!(watcher_event_invalidates(&EventKind::Modify(
            ModifyKind::Metadata(MetadataKind::Any)
        )));
        assert!(watcher_event_invalidates(&EventKind::Modify(
            ModifyKind::Metadata(MetadataKind::Other)
        )));
    }

    /// Regression: biome-lint reading every TS file under Linux atime triggers
    /// notify `Modify(Metadata(AccessTime))` events. Treating those as
    /// invalidations re-parses the entire symbol cache, search index, and
    /// semantic index for every read-only lint pass — wasted work.
    #[test]
    fn modify_metadata_access_time_does_not_invalidate() {
        assert!(!watcher_event_invalidates(&EventKind::Modify(
            ModifyKind::Metadata(MetadataKind::AccessTime)
        )));
    }

    #[test]
    fn modify_metadata_permissions_ownership_extended_do_not_invalidate() {
        // chmod / chown / xattrs don't change content.
        assert!(!watcher_event_invalidates(&EventKind::Modify(
            ModifyKind::Metadata(MetadataKind::Permissions)
        )));
        assert!(!watcher_event_invalidates(&EventKind::Modify(
            ModifyKind::Metadata(MetadataKind::Ownership)
        )));
        assert!(!watcher_event_invalidates(&EventKind::Modify(
            ModifyKind::Metadata(MetadataKind::Extended)
        )));
    }

    #[test]
    fn access_events_do_not_invalidate() {
        // Read syscalls cause an atime feedback loop on Linux when the watcher
        // is watching a directory we read into.
        assert!(!watcher_event_invalidates(&EventKind::Access(
            AccessKind::Open(AccessMode::Read)
        )));
        assert!(!watcher_event_invalidates(&EventKind::Access(
            AccessKind::Read
        )));
        assert!(!watcher_event_invalidates(&EventKind::Access(
            AccessKind::Close(AccessMode::Read)
        )));
    }

    #[test]
    fn other_event_kinds_do_not_invalidate() {
        // `Other`, `Any` — we explicitly opt out of unknown event categories
        // since the existing `Modify(_)` and `Modify(Metadata(Any))` arms
        // already handle the meaningful catch-all cases.
        assert!(!watcher_event_invalidates(&EventKind::Other));
        assert!(!watcher_event_invalidates(&EventKind::Any));
    }

    #[test]
    fn dispatch_panic_response_is_clear_internal_error() {
        let payload: Box<dyn std::any::Any + Send> = Box::new("boom");

        let response = dispatch_panic_response("panic-id", "db_get_state", payload.as_ref());

        assert!(!response.success);
        assert_eq!(response.data["code"], "internal_error");
        assert!(response.data["message"]
            .as_str()
            .unwrap()
            .contains("command 'db_get_state' panicked: boom"));
    }

    #[test]
    fn dispatch_rejects_agent_safety_commands_when_backups_disabled() {
        let temp = TempDir::new().unwrap();
        let mut config = Config {
            project_root: Some(temp.path().to_path_buf()),
            ..Config::default()
        };
        config.backup = BackupConfig {
            enabled: Some(false),
            ..BackupConfig::default()
        };
        let ctx = AppContext::new(
            Box::new(TreeSitterProvider::new()),
            crate::context_storage::isolate(config),
        )
        .with_test_checkpoint_store();
        for command in [
            "undo",
            "undo_preview",
            "edit_history",
            "checkpoint",
            "checkpoint_paths",
            "restore_checkpoint",
            "list_checkpoints",
        ] {
            let response = dispatch(
                RawRequest {
                    id: command.to_string(),
                    command: command.to_string(),
                    params: serde_json::json!({}),
                    session_id: None,
                    lsp_hints: None,
                },
                &ctx,
            );
            assert!(!response.success, "{command} unexpectedly succeeded");
            assert_eq!(
                response.data,
                serde_json::json!({
                    "code": "backups_disabled",
                    "message": "Local history is off on this computer."
                })
            );
        }
        let wrapped = dispatch(
            RawRequest {
                id: "wrapped-history".into(),
                command: "tool_call".into(),
                params: serde_json::json!({"name":"aft_safety", "arguments":{"op":"history", "path":"issue://invalid"}}),
                session_id: None,
                lsp_hints: None,
            },
            &ctx,
        );
        assert_eq!(wrapped.data["code"], "backups_disabled");
    }

    #[test]
    fn push_frame_write_error_requests_shutdown() {
        struct BrokenWriter;

        impl std::io::Write for BrokenWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "stdout closed",
                ))
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let shutdown = std::sync::atomic::AtomicBool::new(false);
        let frame = PushFrame::ConfigureWarnings(ConfigureWarningsFrame::new("/repo", Vec::new()));

        write_push_frame_or_request_shutdown(&mut BrokenWriter, &frame, &shutdown);

        assert!(shutdown.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn status_bar_line_skips_unchanged_fingerprint() {
        let tmp = TempDir::new().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let ctx = make_ctx_with_root(&root);
        // Diagnostics totals count only after server discovery has recorded
        // which language servers apply to the project; a context built
        // without configure never runs discovery. Record an empty applicable
        // set so the report published below is the whole project's answer.
        ctx.lsp().store_empty_project_applicability_for_test();
        ctx.update_status_bar_todos(Some(4));
        {
            let key = ServerKey {
                kind: ServerKind::TypeScript(None),
                root: root.clone(),
            };
            let file = root.join("known.ts");
            std::fs::write(&file, "").unwrap();
            ctx.lsp()
                .diagnostics_store_mut_for_test()
                .publish(key, file.clone(), vec![]);
            ctx.lsp().certify_diagnostic_content_for_test(&file);
        }

        // The bar rides in the agent-visible text, never as a `status_bar` field.
        let with_text = |id: &str| Response::success(id, serde_json::json!({ "text": "body" }));
        let mut first = with_text("one");
        finalize_response(&mut first, &ctx, "session-status", "read");
        assert_eq!(first.data["text"], "body\n\n[AFT E0 W0 | T4]");
        assert!(first.data.get("status_bar").is_none());

        let mut unchanged = with_text("two");
        finalize_response(&mut unchanged, &ctx, "session-status", "read");
        assert_eq!(unchanged.data["text"], "body");

        ctx.update_status_bar_todos(Some(5));
        let mut changed = with_text("three");
        finalize_response(&mut changed, &ctx, "session-status", "read");
        assert_eq!(changed.data["text"], "body\n\n[AFT E0 W0 | T5]");
    }

    #[test]
    fn configure_warning_drain_drops_stale_generation() {
        let tmp = TempDir::new().unwrap();
        let ctx = make_ctx_with_root(tmp.path());
        let (frame_tx, frame_rx) = std::sync::mpsc::channel();
        ctx.set_progress_sender(Some(std::sync::Arc::new(Box::new(move |frame| {
            let _ = frame_tx.send(frame);
        }))));

        let warnings_tx = ctx.configure_warnings_sender();
        let current_generation = ctx.advance_configure_generation();
        warnings_tx
            .send((
                current_generation - 1,
                ConfigureWarningsFrame::new("/stale", Vec::new()),
            ))
            .unwrap();
        warnings_tx
            .send((
                current_generation,
                ConfigureWarningsFrame::new("/current", Vec::new()),
            ))
            .unwrap();

        aft::runtime_drain::drain_configure_warning_events(&ctx);

        let frame = frame_rx.try_recv().expect("current warning frame");
        match frame {
            PushFrame::ConfigureWarnings(frame) => {
                assert_eq!(frame.project_root, "/current");
            }
            other => panic!("unexpected frame: {other:?}"),
        }
        assert!(frame_rx.try_recv().is_err());
    }

    #[test]
    fn gitignore_write_rebuilds_before_filtering_same_batch_paths() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let gitignore = root.join(".gitignore");
        let ignored = root.join("foo.txt");
        let kept = root.join("bar.txt");
        std::fs::write(&ignored, "ignored").unwrap();
        std::fs::write(&kept, "kept").unwrap();

        let ctx = make_ctx_with_root(root);
        with_neutralized_global_gitignore(|| ctx.rebuild_gitignore());
        assert!(ctx.gitignore().is_none());

        std::fs::write(&gitignore, "foo.txt\n").unwrap();
        with_neutralized_global_gitignore(|| ctx.rebuild_gitignore());
        let changed =
            filter_watcher_raw_paths(&ctx, vec![gitignore.clone(), ignored.clone(), kept.clone()]);

        let gitignore = std::fs::canonicalize(gitignore).unwrap();
        let ignored = std::fs::canonicalize(ignored).unwrap();
        let kept = std::fs::canonicalize(kept).unwrap();
        assert!(changed.ignore_file_changed);
        assert!(changed.changed.contains(&gitignore));
        assert!(!changed.changed.contains(&ignored));
        assert!(changed.changed.contains(&kept));
    }

    #[test]
    fn infra_ignore_file_does_not_request_corpus_refresh_but_project_aftignore_does() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let infra_gitignore = root.join("node_modules").join("pkg").join(".gitignore");
        std::fs::create_dir_all(infra_gitignore.parent().unwrap()).unwrap();
        std::fs::write(&infra_gitignore, "dist/\n").unwrap();

        let ctx = make_ctx_with_root(root);
        let changed = filter_watcher_raw_paths(&ctx, vec![infra_gitignore]);

        assert!(!changed.ignore_file_changed);
        assert!(changed.changed.is_empty());

        let aftignore = root.join(".aftignore");
        std::fs::write(&aftignore, "ignored/\n").unwrap();
        let changed = filter_watcher_raw_paths(&ctx, vec![aftignore.clone()]);

        let aftignore = std::fs::canonicalize(aftignore).unwrap();
        assert!(changed.ignore_file_changed);
        assert!(changed.changed.contains(&aftignore));
    }

    #[test]
    fn project_git_info_exclude_requests_corpus_refresh_without_indexing_git_dir() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let git_info = root.join(".git").join("info");
        std::fs::create_dir_all(&git_info).unwrap();
        let exclude = git_info.join("exclude");
        std::fs::write(&exclude, "ignored/\n").unwrap();

        let ctx = make_ctx_with_root(root);
        let changed = filter_watcher_raw_paths(&ctx, vec![exclude]);

        assert!(changed.ignore_file_changed);
        assert!(changed.changed.is_empty());
    }

    #[test]
    fn shared_git_info_exclude_requests_corpus_refresh_without_indexing_external_file() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let common = TempDir::new().unwrap();
        let git_info = common.path().join("info");
        std::fs::create_dir_all(&git_info).unwrap();
        let exclude = git_info.join("exclude");
        std::fs::write(&exclude, "ignored/\n").unwrap();

        let ctx = make_ctx_with_root(root);
        ctx.set_cache_role(false, Some(common.path().to_path_buf()));
        let changed = filter_watcher_raw_paths(&ctx, vec![exclude]);

        assert!(changed.ignore_file_changed);
        assert!(changed.changed.is_empty());
    }

    #[test]
    fn watcher_error_clears_receiver_and_marks_degraded() {
        let tmp = TempDir::new().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let ctx = make_ctx_with_root(&root);
        let watcher_tx = install_watcher_rx(&ctx);
        watcher_tx
            .send(WatcherDispatchEvent::Error(
                "watcher init failed".to_string(),
            ))
            .unwrap();

        drain_watcher_events(&ctx);

        assert!(ctx.watcher_rx().lock().is_none());
        assert!(ctx
            .degraded_reasons()
            .contains(&"watcher_unavailable".to_string()));
        let status = ctx.build_status_snapshot();
        assert!(status["degraded"].as_bool().unwrap_or(false));
        assert_eq!(
            status["degraded_reasons"],
            serde_json::json!(["watcher_unavailable"])
        );
    }

    #[test]
    fn project_root_deleted_control_drops_watcher_rx_and_marks_degraded() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        let ctx = make_ctx_with_root(&root);
        ctx.set_canonical_cache_root(root);

        let watcher_tx = install_watcher_rx(&ctx);
        tmp.close().expect("delete project root");
        watcher_tx.send(WatcherDispatchEvent::RootDeleted).unwrap();

        drain_watcher_events(&ctx);

        assert!(ctx.watcher_rx().lock().is_none());
        assert!(ctx
            .degraded_reasons()
            .contains(&"project_root_deleted".to_string()));
    }

    #[test]
    fn watcher_semantic_refresh_includes_vue_extension() {
        let tmp = TempDir::new().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let file = root.join("App.vue");
        std::fs::write(&file, "<script setup>const n = 1;</script>").unwrap();

        let ctx = make_ctx_with_root(&root);
        *ctx.semantic_index()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(SemanticIndex::new(root.clone(), 3));
        *ctx.semantic_index_status()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = SemanticIndexStatus::ready();
        let (request_rx, _event_tx) = install_semantic_refresh_channels(&ctx);
        let watcher_tx = install_watcher_rx(&ctx);
        watcher_tx.send(watcher_paths_event(file.clone())).unwrap();

        drain_watcher_events(&ctx);

        match request_rx
            .recv_timeout(RECV_DISPATCH_TIMEOUT)
            .expect("semantic refresh request")
        {
            SemanticRefreshRequest::Files { paths } => assert_eq!(paths, vec![file]),
            SemanticRefreshRequest::Corpus => panic!("unexpected corpus refresh"),
        }
    }

    #[test]
    fn watcher_rescan_required_coalesces_and_requests_one_corpus_refresh() {
        let tmp = TempDir::new().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let file = root.join("lib.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();

        let ctx = AppContext::new(
            Box::new(TreeSitterProvider::new()),
            crate::context_storage::isolate(Config {
                project_root: Some(root.clone()),
                indexes: aft::config::IndexesConfig {
                    trigram: false,
                    semantic: true,
                    callgraph: true,
                },
                ..Config::default()
            }),
        )
        .with_test_checkpoint_store();
        ctx.set_canonical_cache_root(root.clone());
        ctx.rebuild_gitignore();
        *ctx.semantic_index()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(SemanticIndex::new(root, 3));
        *ctx.semantic_index_status()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = SemanticIndexStatus::ready();
        let (request_rx, _event_tx) = install_semantic_refresh_channels(&ctx);
        let watcher_tx = install_watcher_rx(&ctx);
        watcher_tx.send(watcher_paths_event(file.clone())).unwrap();
        watcher_tx
            .send(WatcherDispatchEvent::RescanRequired(
                aft::watcher_filter::RescanReason::Unknown,
            ))
            .unwrap();
        watcher_tx
            .send(WatcherDispatchEvent::RescanRequired(
                aft::watcher_filter::RescanReason::Unknown,
            ))
            .unwrap();
        watcher_tx.send(watcher_paths_event(file)).unwrap();

        drain_watcher_events(&ctx);

        match request_rx
            .recv_timeout(RECV_DISPATCH_TIMEOUT)
            .expect("semantic corpus refresh request")
        {
            SemanticRefreshRequest::Corpus => {}
            SemanticRefreshRequest::Files { paths } => {
                panic!("expected corpus refresh, got file refresh for {paths:?}")
            }
        }
        assert!(request_rx
            .recv_timeout(std::time::Duration::from_millis(50))
            .is_err());
    }

    #[test]
    fn semantic_refresh_circuit_breaker_is_per_app_context() {
        let root_a = TempDir::new().unwrap();
        let root_b = TempDir::new().unwrap();
        let ctx_a = make_ctx_with_root(root_a.path());
        let ctx_b = make_ctx_with_root(root_b.path());

        for _ in 0..BREAKER_TRIP_THRESHOLD {
            record_semantic_refresh_transient_failure(&ctx_a, &transient_embedding_error());
        }

        assert!(semantic_refresh_circuit_is_open(&ctx_a));
        assert_eq!(
            semantic_refresh_transient_failure_count_for_test(&ctx_a),
            BREAKER_TRIP_THRESHOLD
        );
        assert!(!semantic_refresh_circuit_is_open(&ctx_b));
        assert_eq!(semantic_refresh_transient_failure_count_for_test(&ctx_b), 0);
        assert!(!semantic_refresh_probe_is_scheduled_for_test(&ctx_b));
    }

    #[test]
    fn semantic_refresh_retry_attempt_cap_stashes_path_without_hot_timer() {
        let tmp = TempDir::new().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let file = root.join("cap.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();

        with_semantic_retry_backoff_ms(1, || {
            let ctx = make_ctx_with_root(&root);
            let (request_rx, _event_tx) = install_semantic_refresh_channels(&ctx);
            let error = transient_embedding_error();

            for _ in 0..MAX_RETRY_ATTEMPTS {
                assert!(schedule_semantic_refresh_retry(
                    &ctx,
                    vec![file.clone()],
                    &error
                ));
                assert_eq!(recv_files_request(&request_rx), vec![file.clone()]);
            }

            assert!(schedule_semantic_refresh_retry(
                &ctx,
                vec![file.clone()],
                &error
            ));
            assert!(request_rx
                .recv_timeout(std::time::Duration::from_millis(50))
                .is_err());
            assert_eq!(ctx.take_pending_semantic_index_paths(), vec![file]);
        });
    }

    #[test]
    fn watcher_diagnostics_clear_emits_status_without_semantic_change() {
        let tmp = TempDir::new().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let file = root.join("gone.txt");
        std::fs::write(&file, "deleted").unwrap();

        let ctx = make_ctx_with_root(&root);
        // Diagnostics totals count only after server discovery has recorded
        // which language servers apply to the project; a context built
        // without configure never runs discovery. Record an empty applicable
        // set so the report published below is the whole project's answer.
        ctx.lsp().store_empty_project_applicability_for_test();
        ctx.update_status_bar_todos(Some(4));
        {
            let key = ServerKey {
                kind: ServerKind::TypeScript(None),
                root: root.clone(),
            };
            let mut lsp = ctx.lsp();
            lsp.diagnostics_store_mut_for_test()
                .publish(key, file.clone(), vec![err_diag(&file)]);
            lsp.certify_diagnostic_content_for_test(&file);
        }
        assert_eq!(ctx.status_bar_counts().unwrap().errors, 1);

        std::fs::remove_file(&file).unwrap();
        let rx = status_frame_rx(&ctx);
        let watcher_tx = install_watcher_rx(&ctx);
        watcher_tx.send(watcher_paths_event(file)).unwrap();

        drain_watcher_events(&ctx);

        let snapshot = recv_status_changed(&rx);
        assert!(snapshot["status_bar"].get("errors").is_none());
        assert_eq!(ctx.status_bar_counts(), None);
    }
}

#[cfg(test)]
mod config_pin_tests {
    use super::{dispatch, DISPATCH_CONFIG_PROBE};
    use aft::config::Config;
    use aft::context::AppContext;
    use aft::parser::TreeSitterProvider;
    use aft::protocol::RawRequest;
    use std::sync::{Arc, Mutex};

    #[test]
    fn dispatch_keeps_the_config_it_was_admitted_with() {
        let ctx = AppContext::new(
            Box::new(TreeSitterProvider::new()),
            crate::context_storage::isolate(Config::default()),
        )
        .with_test_checkpoint_store();
        assert_eq!(
            ctx.config().file_access.outside_project,
            aft_base::config::OutsideProject::Ask
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_in_probe = Arc::clone(&seen);
        DISPATCH_CONFIG_PROBE.with(|probe| {
            *probe.borrow_mut() = Some(Box::new(move |ctx: &AppContext| {
                seen_in_probe.lock().unwrap().push(
                    ctx.config().file_access.outside_project
                        == aft_base::config::OutsideProject::Refuse,
                );
                // A live config reload publishes from another thread while
                // this request is running.
                std::thread::scope(|scope| {
                    scope.spawn(|| {
                        ctx.update_config(|config| {
                            config.file_access.outside_project =
                                aft_base::config::OutsideProject::Refuse
                        })
                    });
                });
                seen_in_probe.lock().unwrap().push(
                    ctx.config().file_access.outside_project
                        == aft_base::config::OutsideProject::Refuse,
                );
            }));
        });
        let request: RawRequest = serde_json::from_value(serde_json::json!({
            "id": "pin",
            "command": "ping",
        }))
        .unwrap();
        let response = dispatch(request, &ctx);
        DISPATCH_CONFIG_PROBE.with(|probe| probe.borrow_mut().take());

        assert!(response.success);
        assert_eq!(*seen.lock().unwrap(), vec![false, false]);
        // The next request sees the publication.
        assert_eq!(
            ctx.config().file_access.outside_project,
            aft_base::config::OutsideProject::Refuse
        );
    }
}

#[cfg(test)]
mod policy_environment_startup_tests {
    #[test]
    fn both_entry_modes_register_policy_environment_before_config_or_context() {
        // A Windows checkout may convert line endings to CRLF, so search a
        // copy with LF endings.
        let source = include_str!("main.rs").replace("\r\n", "\n");
        // `main` answers help, version, manifest and doctor before handing the
        // rest of startup to `run`, which builds config and runtime contexts.
        let (_, main) = source
            .split_once("\nfn run(invocation: Option<cli::help::Invocation<'_>>) {\n")
            .unwrap();
        let (main, _) = main.split_once("\n}\n").unwrap();
        let registration = main
            .find("aft::commands::policy_environment::register();")
            .expect("main registers worker policy");
        for (call, expected_count) in [
            ("aft::subc::AdoptedRegistration::adopt(", 1),
            ("cli::fix_config::run(", 1),
            ("aft::subc_config::startup_cortexkit_user_config_path(", 1),
            ("aft::subc_config::startup_module_user_config_path(", 1),
            ("AppContext::from_app(", 2),
            ("Config::default(", 2),
        ] {
            let sites: Vec<_> = main.match_indices(call).collect();
            assert_eq!(sites.len(), expected_count, "startup sites for {call}");
            assert!(
                sites.iter().all(|(site, _)| registration < *site),
                "worker policy must be registered before {call}"
            );
        }
    }
}

#[cfg(test)]
mod cache_command_tests {
    use super::run_cache_command;
    use std::ffi::OsString;

    fn argv(words: &[&str]) -> Vec<OsString> {
        words.iter().map(OsString::from).collect()
    }

    #[test]
    fn cache_clean_old_help_skips_the_consumed_subcommand_word() {
        // `aft cache clean-old --help` arrives as ["aft", "cache",
        // "clean-old", "--help"]; clean_old only accepts ["--help"], so the
        // dispatcher must drop the three leading words. Passing them through
        // fails with "Unexpected argument: clean-old" (exit 2).
        assert_eq!(
            run_cache_command(
                "cache clean-old",
                argv(&["aft", "cache", "clean-old", "--help"])
            ),
            0
        );
    }

    #[test]
    fn bare_cache_prints_the_group_help() {
        // Bare `aft cache` is answered by early exit before dispatch; the
        // dispatcher keeps the same output as a backstop.
        assert_eq!(run_cache_command("cache", argv(&["aft", "cache"])), 0);
    }
}
