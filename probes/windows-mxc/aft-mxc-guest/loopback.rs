use std::net::IpAddr;
use std::path::Path;
use std::process::{self, Command, Stdio};
use std::{env, fs};

use anyhow::{ensure, Context, Result};

use crate::{loopback_socket as socket, protocol};

pub(super) fn dispatch(args: &[String]) -> Result<()> {
    let argument = args[1].as_str();
    if args[0] == "loopback-client" {
        return socket::client(argument.parse()?);
    }
    let ip = argument.parse::<IpAddr>()?;
    match args[0].as_str() {
        "loopback-self" => socket::same_process(ip),
        "loopback-split" => split(ip),
        "loopback-server" => {
            let (listener, addr) = socket::listen(ip)?;
            protocol::marker(Path::new(&args[2]), addr.to_string())
                .context("publish listener address")?;
            socket::serve(&listener)
        }
        _ => unreachable!(),
    }
}

fn split(ip: IpAddr) -> Result<()> {
    // Both processes run under the same MXC launch. The child publishes its
    // endpoint only once it has bound, so a failed bind cannot look like a refused connect.
    let ready = format!("guest-loopback-{}.ready", process::id());
    let mut child = Command::new(env::current_exe()?)
        .args(["loopback-server", &ip.to_string(), &ready])
        .stdin(Stdio::null())
        .spawn()
        .context("spawn guest server child")?;
    println!(
        "guest client PID={}, server PID={}",
        process::id(),
        child.id()
    );
    let client = match socket::wait_ready(Path::new(&ready), || Ok(child.try_wait()?.is_some())) {
        Ok(addr) => socket::client(addr),
        Err(error) => {
            eprintln!("guest client NOT RUN: {error:#}");
            Err(error)
        }
    };
    let status = child.wait().context("wait for guest server child")?;
    println!("guest server child exit: {status}");
    if let Err(error) = fs::remove_file(&ready) {
        if error.kind() != std::io::ErrorKind::NotFound {
            eprintln!("remove guest listener readiness file: {error}");
        }
    }
    client?;
    ensure!(status.success(), "guest server child failed");
    Ok(())
}
