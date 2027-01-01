use crate::signals::install_subc_signal_handler;
use crate::{
    dispatch::{dispatch, Dispatch},
    doctor, offline_manifest,
};
use aft::config::Config;
use aft::context::{App, AppContext};
use aft_tools::cli;
#[cfg(windows)]
use std::io;
#[cfg(feature = "test-hooks")]
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// Exit status for a daemon connection that ended without a Goodbye. Non-zero so
/// the supervisor respawns the module (it reads exit 0 as a stop request and
/// never respawns), distinct from 1 (attach/auth failure) and 2 (usage).
const SUBC_CONNECTION_LOST_EXIT_CODE: i32 = 3;
/// Distinct from a lost connection so the supervisor's ledger separates "the
/// daemon went away" from "a worker panicked"; both must respawn.
const SUBC_ACTOR_FATAL_EXIT_CODE: i32 = 4;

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
pub(crate) const DURABLE_LOG_EXIT_FLUSH: Duration = Duration::from_secs(2);

/// Flush the logs before `process::exit`, which skips every destructor
/// and would otherwise drop the lines still queued for the log writer: the
/// ones that explain the exit.
pub(crate) fn exit_after_log_flush(code: i32) -> i32 {
    aft_engine::shutdown_lsp_install_processes_at_exit();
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
                "startup::rayon_thread_tests::global_rayon_worker_names",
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

pub(super) fn run_process(
    stdin_loop: Option<fn(Dispatch)>,
    build_git_sha: Option<&'static str>,
    build_git_sha_absence_reason: Option<&'static str>,
) -> std::process::ExitCode {
    use std::ffi::OsStr;

    let mut args = std::env::args_os().skip(1);
    let first = args.next();
    if first.as_deref() == Some(OsStr::new(aft_documents::process::ENTRY_ARG)) {
        return aft_documents::process::run_entry(&args.collect::<Vec<_>>());
    }
    #[cfg(target_os = "macos")]
    if first.as_deref() == Some(OsStr::new(aft_documents::process::HEIC_DECODER_ENTRY_ARG)) {
        return aft_documents::process::run_heic_decoder_entry(&args.collect::<Vec<_>>());
    }
    #[cfg(target_os = "macos")]
    if first.as_deref() == Some(OsStr::new(aft_documents::process::RECOGNISER_ENTRY_ARG)) {
        return aft_documents::process::run_recogniser_entry(&args.collect::<Vec<_>>());
    }
    #[cfg(any(target_os = "linux", windows))]
    if first.as_deref() == Some(OsStr::new(aft_documents::process::RECOGNISER_ENTRY_ARG)) {
        return aft_documents::process::run_recogniser_entry(
            &args.collect::<Vec<_>>(),
            aft_index::scan_models::open_for_child,
        );
    }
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
    }
    aft_base::awake_time::mark_process_start();
    // Run everything on a thread with an explicit stack size, so every platform
    // gives a request the same stack instead of the operating system's
    // main-thread default. The name stays "main" so panic messages and logs
    // read the same as before.
    let entry = thread::Builder::new()
        .name("main".to_string())
        .stack_size(ENTRY_THREAD_STACK_BYTES)
        .spawn(move || run_entry(stdin_loop, build_git_sha, build_git_sha_absence_reason))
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

fn run_entry(
    stdin_loop: Option<fn(Dispatch)>,
    build_git_sha: Option<&'static str>,
    build_git_sha_absence_reason: Option<&'static str>,
) -> std::process::ExitCode {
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
    let gh_shim = aft::gh_shim::is_shim_invocation(&executable, &args);
    if !gh_shim && args.is_empty() && stdin_loop.is_none() {
        cortexkit_cli_output::errln!(
            "aft: this version runs as part of CortexKit. Set it up with \"ck setup --with aft\"."
        );
        return std::process::ExitCode::from(2);
    }
    #[cfg(windows)]
    clear_stdio_inheritance();
    let invocation = if gh_shim {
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
            let manifest = offline_manifest::build(build_git_sha, build_git_sha_absence_reason);
            let manifest = serde_json::to_string(&manifest).expect("serialize AFT manifest");
            print_document(&format!("{manifest}\n"));
            return std::process::ExitCode::SUCCESS;
        }
        if invocation.is_doctor() {
            return doctor::run(&args[1..]);
        }
        Some(invocation)
    };
    run(invocation, stdin_loop, build_git_sha);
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

fn run(
    invocation: Option<cli::help::Invocation<'_>>,
    stdin_loop: Option<fn(Dispatch)>,
    build_git_sha: Option<&'static str>,
) {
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
        aft::launch_nonce::initialize_binary_build_revision(build_git_sha),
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
    // this build reads. Placement uses it to check whether the binary can read
    // the storage root's formats, so it must not open storage, initialize logs,
    // or probe PATH.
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
    // Presence of --subc => subc mode; absence => standalone.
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
        register_runtime_hooks();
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
                aft_engine::shutdown_lsp_install_processes_at_exit();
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

    if let Some(serve_stdin) = stdin_loop {
        tracing::info!(pid = std::process::id(), "standalone bridge started");
        register_runtime_hooks();
        serve_stdin(dispatch);
    }
}

pub(crate) fn register_runtime_hooks() {
    aft::commands::configure::register_runtime_hooks();
    aft::commands::register_shell_handlers();
    aft::subc::register_tool_callbacks();
}

pub(crate) fn log_subc_attach_failure(
    connection_file: &std::path::Path,
    error: &aft::subc::SubcError,
) {
    tracing::error!(
        code = error.code(),
        path = %connection_file.display(),
        error = %error,
        "subc attach failed"
    );
}

#[cfg(test)]
mod policy_environment_startup_tests {
    #[test]
    fn both_entry_modes_register_policy_environment_before_config_or_context() {
        // A Windows checkout may convert line endings to CRLF, so search a
        // copy with LF endings.
        let source = include_str!("startup.rs").replace("\r\n", "\n");
        // Early CLI replies precede `run`, which registers policy before any
        // runtime is constructed, including the one entered through pipe::run.
        let (_, startup) = source.split_once("\nfn run(\n").unwrap();
        let (startup, _) = startup.split_once("\n}\n").unwrap();
        let registration = startup
            .find("aft::commands::policy_environment::register();")
            .expect("startup registers worker policy");
        for (call, expected_count) in [
            ("aft::subc::AdoptedRegistration::adopt(", 1),
            ("cli::fix_config::run(", 1),
            ("aft::subc_config::startup_module_user_config_path(", 1),
            ("AppContext::from_app(", 1),
            ("Config::default(", 1),
            ("serve_stdin(dispatch)", 1),
        ] {
            let sites: Vec<_> = startup.match_indices(call).collect();
            assert_eq!(sites.len(), expected_count, "startup sites for {call}");
            assert!(
                sites.iter().all(|(site, _)| registration < *site),
                "worker policy must be registered before {call}"
            );
        }
        #[cfg(feature = "stdin-loop")]
        {
            assert!(include_str!("aft_pipe.rs").contains("Some(pipe::run)"));
            let pipe = include_str!("pipe/mod.rs");
            for call in [
                "aft::subc_config::startup_cortexkit_user_config_path(",
                "AppContext::from_app(",
                "Config::default(",
            ] {
                assert_eq!(
                    pipe.matches(call).count(),
                    1,
                    "pipe startup site for {call}"
                );
            }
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
