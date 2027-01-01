#[cfg(any(target_os = "linux", target_os = "macos"))]
mod isolation;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod relay;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod report;

#[cfg(any(target_os = "linux", target_os = "macos"))]
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn main() -> std::process::ExitCode {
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
