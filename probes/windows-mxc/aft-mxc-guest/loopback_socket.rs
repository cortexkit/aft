use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};
use std::{fs, thread};

use anyhow::{ensure, Context, Result};

const IO_TIMEOUT: Duration = Duration::from_secs(3);
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(5);
const READY_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(25);

pub(crate) fn listen(ip: IpAddr) -> Result<(TcpListener, SocketAddr)> {
    let listener = TcpListener::bind((ip, 0)).with_context(|| format!("bind/listen on {ip}"))?;
    let addr = listener.local_addr().context("listener local address")?;
    println!("listening on {addr}");
    Ok((listener, addr))
}

pub(crate) fn wait_ready(
    path: &Path,
    mut finished: impl FnMut() -> Result<bool>,
) -> Result<SocketAddr> {
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        match fs::read_to_string(path) {
            Ok(data) => return data.parse().context("parse listener's readiness address"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("read listener's readiness file"),
        }
        ensure!(
            !finished()?,
            "listener process finished without publishing an address"
        );
        ensure!(
            Instant::now() < deadline,
            "listener readiness timed out after {READY_TIMEOUT:?}"
        );
        thread::sleep(POLL);
    }
}

pub(crate) fn serve(listener: &TcpListener) -> Result<()> {
    serve_until(listener, ACCEPT_TIMEOUT, || false)
}

pub(crate) fn serve_until(
    listener: &TcpListener,
    timeout: Duration,
    finished: impl Fn() -> bool,
) -> Result<()> {
    listener
        .set_nonblocking(true)
        .context("set nonblocking listener")?;
    let deadline = Instant::now() + timeout;
    let (mut stream, peer) = loop {
        match listener.accept() {
            Ok(connection) => break connection,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                ensure!(
                    !finished(),
                    "client command finished before the server accepted a connection"
                );
                ensure!(
                    Instant::now() < deadline,
                    "accept timed out after {timeout:?}"
                );
                thread::sleep(POLL);
            }
            Err(error) => return Err(error).context("accept"),
        }
    };
    println!("accepted from {peer}");
    stream
        .set_nonblocking(false)
        .context("set blocking accepted stream")?;
    set_timeouts(&stream)?;
    let mut request = [0; 4];
    stream.read_exact(&mut request).context("server read")?;
    ensure!(&request == b"ping", "unexpected request {request:?}");
    stream.write_all(b"pong").context("server write")?;
    Ok(())
}

pub(crate) fn client(addr: SocketAddr) -> Result<()> {
    let mut stream = TcpStream::connect_timeout(&addr, IO_TIMEOUT)
        .with_context(|| format!("connect to {addr}"))?;
    println!("connected to {addr}");
    set_timeouts(&stream)?;
    stream.write_all(b"ping").context("client write")?;
    let mut response = [0; 4];
    stream.read_exact(&mut response).context("client read")?;
    ensure!(&response == b"pong", "unexpected response {response:?}");
    println!("TCP round trip completed");
    Ok(())
}

pub(crate) fn same_process(ip: IpAddr) -> Result<()> {
    let (listener, addr) = listen(ip)?;
    thread::scope(|scope| {
        let server = scope.spawn(|| serve(&listener));
        let client = client(addr);
        let server = server.join().expect("server thread panicked");
        if let Err(error) = &server {
            eprintln!("same-process server: {error:#}");
        }
        client.and(server)
    })
}

fn set_timeouts(stream: &TcpStream) -> Result<()> {
    stream
        .set_read_timeout(Some(IO_TIMEOUT))
        .context("set read timeout")?;
    stream
        .set_write_timeout(Some(IO_TIMEOUT))
        .context("set write timeout")?;
    Ok(())
}
