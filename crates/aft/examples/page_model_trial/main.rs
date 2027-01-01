#[cfg(any(target_os = "linux", target_os = "macos"))]
mod isolation;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod relay;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod report;

#[cfg(any(target_os = "linux", target_os = "macos"))]
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn main() -> std::process::ExitCode {
    // AFT starts its text recognition as the program that is running, which
    // is this one here, and not the `--aft` program that reads the PDF.
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() == Some(aft_documents::process::RECOGNISER_ENTRY_ARG.as_ref()) {
        let args: Vec<_> = args.collect();
        #[cfg(target_os = "macos")]
        return aft_documents::process::run_recogniser_entry(&args);
        #[cfg(any(target_os = "linux", windows))]
        return aft_documents::process::run_recogniser_entry(
            &args,
            aft_index::scan_models::open_for_child,
        );
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    match isolation::run() {
        Ok(true) => return std::process::ExitCode::SUCCESS,
        Ok(false) => (),
        Err(error) => eprintln!("page_model_trial: {error}"),
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    eprintln!("page_model_trial requires macOS (or Linux with --fake)");
    std::process::ExitCode::FAILURE
}
