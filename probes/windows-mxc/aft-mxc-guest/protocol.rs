use std::path::Path;
use std::time::{Duration, Instant};
use std::{fs, io, thread};

pub(crate) const FS_DENIED: i32 = 31;
pub(crate) const NETWORK_BLOCKED: i32 = 32;
pub(crate) const MEMORY_BLOCKED: i32 = 33;
pub(crate) const ALLOCATION: usize = 192 * 1024 * 1024;

pub(crate) fn wait_file(file: &Path) -> anyhow::Result<String> {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        match fs::read_to_string(file) {
            Ok(data) => return Ok(data),
            Err(error) if error.kind() == io::ErrorKind::NotFound && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(error) => anyhow::bail!("waiting for {}: {error}", file.display()),
        }
    }
}

pub(crate) fn marker(file: &Path, data: impl AsRef<[u8]>) -> anyhow::Result<()> {
    let complete = file.with_extension("complete");
    fs::write(&complete, data)?;
    fs::rename(complete, file)?;
    Ok(())
}
