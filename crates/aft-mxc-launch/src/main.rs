#[cfg(any(windows, test))]
mod ssh_arguments;
#[cfg(any(windows, test))]
mod startup_retry;
#[cfg(windows)]
mod windows;

#[cfg(windows)]
fn main() {
    std::process::exit(windows::main());
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    std::process::ExitCode::FAILURE
}
