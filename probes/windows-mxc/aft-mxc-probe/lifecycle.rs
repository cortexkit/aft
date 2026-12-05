use std::fs;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::Stdio;

use mxc_sdk::v1::{self, NetworkAction, SpawnOptions};
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE,
};

use crate::protocol::{marker, wait_file};
use crate::{expect, print_result, Fixture, Result};

pub(crate) fn restart(f: &Fixture) -> Result<()> {
    let status = f.helper("background-starter").status()?;
    println!("Host starter exit: {status}");
    anyhow::ensure!(
        status.success(),
        "starter did not establish a running MXC guest"
    );
    let ready = wait_file(&f.rw.join("background.ready"))?;
    println!("Background guest PID before the starter exited: {ready}");
    fs::write(f.rw.join("background.release"), "starter exited")?;
    anyhow::ensure!(wait_file(&f.rw.join("background.survived"))? == "starter exited");
    let log = wait_file(&f.rw.join("background.done"))?;
    println!("Independent launcher result: {log}");
    anyhow::ensure!(log == "exit 0");
    let log = fs::read_to_string(f.scratch.join("background-launcher.log"))?;
    println!("Independent launcher stdout/stderr:\n{log}");
    Ok(())
}

pub(crate) fn starter(f: &Fixture) -> Result<()> {
    let log = fs::File::create(f.scratch.join("background-launcher.log"))?;
    let child = f
        .helper("background-launcher")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()?;
    println!("Independent launcher PID: {}", child.id());
    let ready = wait_file(&f.rw.join("background.ready"));
    if ready.is_err() {
        println!(
            "{}",
            fs::read_to_string(f.scratch.join("background-launcher.log"))?
        );
    }
    ready?;
    // The launcher keeps the live SDK handle; the starter never holds it.
    Ok(())
}

pub(crate) fn launcher(f: &Fixture) -> Result<()> {
    let result = f
        .guest(&["background-guest", "background"])
        .and_then(|result| expect(result, 0, "guest observed host starter exit"));
    let log = match &result {
        Ok(()) => "exit 0".into(),
        Err(e) => format!("error: {e:#}"),
    };
    marker(&f.rw.join("background.done"), log)?;
    result
}

fn open_live(pid: u32) -> Result<OwnedHandle> {
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            pid,
        )?
    };
    let owned = unsafe { OwnedHandle::from_raw_handle(handle.0) };
    anyhow::ensure!(
        unsafe { WaitForSingleObject(handle, 0) } == WAIT_TIMEOUT,
        "PID {pid} was not live at the start of the check"
    );
    Ok(owned)
}

fn reaped(label: &str, process: &OwnedHandle, expected: u32) -> Result<()> {
    let handle = HANDLE(process.as_raw_handle());
    let wait = unsafe { WaitForSingleObject(handle, 3_000) };
    anyhow::ensure!(
        wait == WAIT_OBJECT_0,
        "{label} not reaped: wait={wait:?}, OS error={}",
        io::Error::last_os_error()
    );
    let mut code = 0;
    unsafe {
        GetExitCodeProcess(handle, &mut code)?;
    }
    println!("{label} Windows exit: {code} (0x{code:08x})");
    anyhow::ensure!(code == expected, "{label}: expected exit 0x{expected:08x}");
    Ok(())
}

fn tree(f: &Fixture, name: &str, kill: bool) -> Result<()> {
    let local = |suffix| f.rw.join(format!("{name}.{suffix}"));
    let request = f.request(&f.guest_exe, &["tree-root", name], NetworkAction::Deny);
    let mut process = v1::spawn(request, SpawnOptions::default())?;
    let root = open_live(process.id())?;
    let leaf_pid = wait_file(&local("root"))?.parse::<u32>()?;
    anyhow::ensure!(wait_file(&local("leaf"))?.parse::<u32>()? == leaf_pid);
    let leaf = open_live(leaf_pid)?;
    println!("Known live PIDs: root={}, leaf={leaf_pid}", process.id());
    if kill {
        let result = process.kill();
        println!("SDK kill: {result:?}");
        result?;
        // wait() also tears down the tree; verify kill() before it can do so.
        reaped("root", &root, u32::MAX)?;
        reaped("leaf", &leaf, u32::MAX)?;
    } else {
        fs::write(local("finish"), "exit normally")?;
    }
    let report = process.wait_with_output_detailed()?;
    print_result(&report);
    anyhow::ensure!(!local("survived").exists(), "leaf ran after teardown");
    if kill {
        expect(report, -1, "")?;
    } else {
        reaped("root", &root, 0)?;
        reaped("leaf", &leaf, u32::MAX)?;
        expect(report, 0, "")?;
    }
    Ok(())
}

pub(crate) fn foreground_exit(f: &Fixture) -> Result<()> {
    tree(f, "foreground", false)
}

pub(crate) fn kill_tree(f: &Fixture) -> Result<()> {
    tree(f, "kill", true)
}
