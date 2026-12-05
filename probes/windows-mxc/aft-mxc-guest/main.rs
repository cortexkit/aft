//! Guest operations are a separate executable so it needn't link the SDK's UI dependencies.

use std::path::PathBuf;
use std::process::{self, Command, ExitCode, Stdio};
use std::time::Duration;
use std::{env, fs, io};

use windows::Win32::System::Memory::{
    VirtualAlloc, VirtualFree, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
};

mod loopback;
mod loopback_socket;
mod protocol;
use protocol::{marker, wait_file, ALLOCATION, FS_DENIED, MEMORY_BLOCKED, NETWORK_BLOCKED};

fn guest_io(operation: &str, target: &str) -> i32 {
    let result = match operation {
        "read" => fs::read_to_string(target).map(|data| println!("read: {data}")),
        "write" => fs::write(target, "changed").map(|()| println!("write: completed")),
        "connect" => std::net::TcpStream::connect_timeout(
            &target.parse().expect("numeric endpoint"),
            Duration::from_secs(5),
        )
        .map(|_| println!("TCP connected")),
        _ => unreachable!(),
    };
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{operation} {target}: {e} ({e:?})");
            match (operation, e.raw_os_error(), e.kind()) {
                ("connect", Some(10013 | 10060), _) | ("connect", _, io::ErrorKind::TimedOut) => {
                    NETWORK_BLOCKED
                }
                ("read" | "write", Some(5 | 65), _) => FS_DENIED,
                _ => 2,
            }
        }
    }
}

fn lifecycle(mode: &str, name: &str) -> anyhow::Result<()> {
    let local = |suffix| PathBuf::from(format!("{name}.{suffix}"));
    match mode {
        "background-guest" => {
            marker(&local("ready"), process::id().to_string())?;
            let release = wait_file(&local("release"))?;
            marker(&local("survived"), release)?;
            println!("guest observed host starter exit");
        }
        "tree-root" => {
            let child = Command::new(env::current_exe()?)
                .args(["tree-leaf", name])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            marker(&local("root"), child.id().to_string())?;
            wait_file(&local("finish"))?;
        }
        "tree-leaf" => {
            marker(&local("leaf"), process::id().to_string())?;
            wait_file(&local("release"))?;
            marker(&local("survived"), "leaf was not reaped")?;
        }
        _ => unreachable!(),
    }
    Ok(())
}

fn allocate() -> i32 {
    let address =
        unsafe { VirtualAlloc(None, ALLOCATION, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
    if address.is_null() {
        let error = io::Error::last_os_error();
        eprintln!("VirtualAlloc({ALLOCATION}): {error} ({error:?})");
        return match error.raw_os_error() {
            Some(8 | 14 | 1455 | 1816) => {
                println!("allocation: rejected");
                MEMORY_BLOCKED
            }
            _ => 2,
        };
    }
    println!("allocation: committed {ALLOCATION} bytes");
    if let Err(e) = unsafe { VirtualFree(address, 0, MEM_RELEASE) } {
        eprintln!("VirtualFree: {e} ({e:?})");
        return 2;
    }
    0
}

fn dispatch() -> anyhow::Result<i32> {
    let args: Vec<_> = env::args().skip(1).collect();
    let s = |i: usize| args[i].as_str();
    match s(0) {
        "read" | "write" | "connect" => Ok(guest_io(s(0), s(1))),
        "loopback-self" | "loopback-split" | "loopback-server" | "loopback-client" => {
            loopback::dispatch(&args)?;
            Ok(0)
        }
        "background-guest" | "tree-root" | "tree-leaf" => {
            lifecycle(s(0), s(1))?;
            Ok(0)
        }
        "memory-root" => {
            let own = allocate();
            let leaf = Command::new(env::current_exe()?)
                .arg("memory-leaf")
                .status()?;
            println!("Memory allocation exit: root={own}, descendant={leaf}");
            anyhow::ensure!(
                leaf.code() == Some(own),
                "root and descendant had different outcomes"
            );
            Ok(own)
        }
        "memory-leaf" => Ok(allocate()),
        _ => anyhow::bail!("unknown probe mode {:?}", args),
    }
}

fn main() -> ExitCode {
    match dispatch() {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap()),
        Err(e) => {
            eprintln!("{e:#}");
            ExitCode::FAILURE
        }
    }
}
