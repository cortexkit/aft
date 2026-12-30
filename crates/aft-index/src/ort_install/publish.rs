use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use aft_base::private_storage;
use reqwest::{Client, Url};

use super::{check_cancel, http::Package, invalid, lock, private_file, zip_entry, Pin};

pub(super) const INSTALL_META: &str = ".aft-onnx-installed";
const POLL: Duration = Duration::from_secs(1);
const RECEIVE_LIMIT: Duration = Duration::from_secs(180);

pub(super) async fn install(
    base: &Path,
    pin: Pin,
    client: &Client,
    url: Url,
    usable: impl Fn() -> bool,
    cancelled: impl Fn() -> bool,
) -> io::Result<Option<u64>> {
    check_cancel(&cancelled)?;
    if usable() {
        return Ok(None);
    }
    private_storage::create_dir_all(base)?;
    if !fs::symlink_metadata(base)?.is_dir() {
        return Err(invalid(
            "ONNX Runtime storage must be a directory, not a link",
        ));
    }
    let lock_path = base.join(lock::NAME);
    let guard = loop {
        check_cancel(&cancelled)?;
        if let Some(guard) = lock::InstallLock::try_claim(&lock_path)? {
            break guard;
        }
        interruptible_sleep(POLL, &cancelled).await?;
        if usable() {
            return Ok(None);
        }
    };
    sweep_staging(base, pin.version);
    if usable() {
        return Ok(None);
    }
    let staging = private_storage::create_temp_dir_in(
        base,
        &format!("{}.tmp.{}.", pin.version, std::process::id()),
    )?;
    let result = stage(staging.path(), pin, client, url, &guard, &cancelled).await;
    if cancelled() {
        // The next owner removes this abandoned staging directory. Do not
        // wait on a filesystem cleanup during a module restart.
        staging.keep();
        return Err(io::ErrorKind::Interrupted.into());
    }
    let bytes = result?;
    guard.ensure_owned()?;
    if usable() {
        return Ok(None);
    }
    check_cancel(&cancelled)?;
    publish(staging.path(), &base.join(pin.version))?;
    Ok(Some(bytes))
}

async fn stage(
    staging: &Path,
    pin: Pin,
    client: &Client,
    url: Url,
    guard: &lock::InstallLock,
    cancelled: &impl Fn() -> bool,
) -> io::Result<u64> {
    let install = staging.join("install");
    private_storage::create_dir(&install)?;
    let (versioned, abi) = library_names(pin);
    let library = install.join(&versioned);
    let mut output = private_file(&library, false)?;
    let fallback = staging.join("runtime.nupkg");
    let mut package = Package {
        client,
        url,
        fallback: &fallback,
        total: 0,
        received: 0,
        full: None,
    };
    let receive = zip_entry::extract(&mut package, pin.entry, &mut output, || {
        check_cancel(cancelled)
    });
    tokio::select! {
        biased;
        result = monitor(guard, cancelled) => result?,
        result = tokio::time::timeout(RECEIVE_LIMIT, receive) => result
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "ONNX Runtime transfer exceeded its time limit"))??,
    }
    check_cancel(cancelled)?;
    output.sync_all()?;
    drop(output);
    if crate::ort_pin::sha256_file(&library)? != pin.sha256 {
        return Err(invalid("downloaded ONNX Runtime library hash not accepted"));
    }
    link_library(&install, pin.lib(), &versioned, abi.as_deref())?;
    let mut metadata = private_file(&install.join(INSTALL_META), false)?;
    write!(
        metadata,
        "{}",
        serde_json::json!({
            "version": pin.version,
            "installedAt": aft_base::logging::format_utc_timestamp(),
            "sha256": pin.sha256,
        })
    )?;
    metadata.sync_all()?;
    Ok(package.received)
}

async fn monitor(guard: &lock::InstallLock, cancelled: &impl Fn() -> bool) -> io::Result<()> {
    let mut beat = tokio::time::interval(Duration::from_secs(30));
    loop {
        check_cancel(cancelled)?;
        tokio::select! {
            _ = beat.tick() => guard.refresh()?,
            _ = tokio::time::sleep(Duration::from_millis(100)) => {},
        }
    }
}

fn library_names(pin: Pin) -> (String, Option<String>) {
    match pin.lib() {
        "libonnxruntime.so" => (
            format!("libonnxruntime.so.{}", pin.version),
            Some(format!(
                "libonnxruntime.so.{}",
                pin.version.split('.').next().unwrap()
            )),
        ),
        "libonnxruntime.dylib" => (format!("libonnxruntime.{}.dylib", pin.version), None),
        name => (name.to_owned(), None),
    }
}

#[cfg(unix)]
fn link_library(path: &Path, name: &str, versioned: &str, abi: Option<&str>) -> io::Result<()> {
    use std::os::unix::fs::symlink;
    if let Some(abi) = abi {
        symlink(versioned, path.join(abi))?;
    }
    if name != versioned {
        symlink(abi.unwrap_or(versioned), path.join(name))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn link_library(_: &Path, _: &str, _: &str, _: Option<&str>) -> io::Result<()> {
    Ok(())
}

fn publish(staging: &Path, target: &Path) -> io::Result<()> {
    let backup = backup_name(staging, target);
    let had_target = match fs::symlink_metadata(target) {
        Ok(_) => {
            fs::rename(target, &backup)?;
            true
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };
    if let Err(error) = fs::rename(staging.join("install"), target) {
        if had_target {
            fs::rename(&backup, target)?;
        }
        return Err(error);
    }
    if had_target {
        let _ = remove_entry(&backup);
    }
    Ok(())
}

fn backup_name(staging: &Path, target: &Path) -> PathBuf {
    let name = staging
        .file_name()
        .unwrap()
        .to_string_lossy()
        .replacen(".tmp.", ".backup.", 1);
    target.with_file_name(name)
}

fn remove_entry(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

fn sweep_staging(base: &Path, version: &str) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    let prefix = format!("{version}.tmp.");
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some((pid, _)) = name
            .to_str()
            .and_then(|name| name.strip_prefix(&prefix))
            .and_then(|name| name.split_once('.'))
        else {
            continue;
        };
        let alive = pid
            .parse::<u32>()
            .ok()
            .filter(|pid| *pid != 0)
            .is_some_and(crate::fs_lock::process_alive);
        let old_windows = cfg!(windows)
            && entry
                .metadata()
                .and_then(|meta| meta.modified())
                .is_ok_and(|modified| lock::age(modified) > lock::STALE_AGE);
        if !alive || old_windows {
            let _ = remove_entry(&entry.path());
        }
    }
}

pub(super) async fn interruptible_sleep(
    duration: Duration,
    cancelled: &impl Fn() -> bool,
) -> io::Result<()> {
    let deadline = tokio::time::Instant::now() + duration;
    while tokio::time::Instant::now() < deadline {
        check_cancel(cancelled)?;
        tokio::time::sleep_until(
            deadline.min(tokio::time::Instant::now() + Duration::from_millis(100)),
        )
        .await;
    }
    check_cancel(cancelled)
}
