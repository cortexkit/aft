//! Standalone workloads for Windows MXC. This binary must
//! not link the MXC SDK or depend on a shell to perform the checks.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

fn main() -> io::Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let code = match args[0].as_str() {
        "read" => match std::fs::read_to_string(&args[1]) {
            Ok(data) => { println!("READ {data}"); 0 }
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => { println!("READ_DENIED"); 31 }
            Err(error) => return Err(error),
        },
        "escape-read" => {
            // Count every invocation, even if a later assertion fails.
            std::fs::OpenOptions::new().create(true).append(true).open(&args[2])?
                .write_all(b"once\n")?;
            assert_eq!(std::env::var("AFT_ESCAPE_TEST").as_deref(), Ok("approved"));
            assert!(std::env::var_os("SUBC_CREDENTIAL_TEST").is_none());
            println!("READ {}", std::fs::read_to_string(&args[1])?);
            0
        }
        "write" => match std::fs::write(&args[1], "changed") {
            Ok(()) => { println!("WRITE_OK"); 0 }
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => { println!("WRITE_DENIED"); 31 }
            Err(error) => return Err(error),
        },
        "file-changes" => file_changes(Path::new(&args[1])),
        "temp-file-changes" => {
            let folder = tempfile_changes_fixture()?;
            file_changes(&folder)
        },
        "connect" => {
            let endpoint = args[1].parse::<SocketAddr>().unwrap();
            match TcpStream::connect_timeout(&endpoint, Duration::from_secs(3)) {
                Ok(_) => { println!("TCP_CONNECTED"); 0 }
                Err(error) if error.raw_os_error() == Some(10013) => { println!("TCP_DENIED"); 32 }
                Err(error) => return Err(error),
            }
        }
        "memory" => allocate()?,
        "env-provider" => {
            // Write evidence outside captured provider stderr, which also includes
            // launcher diagnostics and may hide the guest's assertion details.
            let mut diagnostic = std::fs::File::create("provider-diagnostic.txt").ok();
            if let Some(file) = &mut diagnostic {
                if let Ok(panic_file) = file.try_clone() {
                    let default_hook = std::panic::take_hook();
                    std::panic::set_hook(Box::new(move |panic| {
                        let _ = writeln!(&panic_file, "{panic}");
                        default_hook(panic);
                    }));
                }
                let _ = writeln!(file, "args = {args:?}");
                for name in ["TEMP", "TMP", "TMPDIR"] {
                    let _ = writeln!(file, "{name} = {:?}", std::env::var_os(name));
                }
            }
            let temp = std::env::temp_dir();
            if let Some(file) = &mut diagnostic {
                let _ = writeln!(file, "std::env::temp_dir() = {temp:?}");
            }
            assert_eq!(args[1], r#"space and "quotes""#);
            assert_eq!(temp.file_name().and_then(|name| name.to_str()), Some("mxc-temp"));
            let control = temp.parent().and_then(Path::parent).unwrap().join("control");
            let list_controls = std::fs::read_dir(&control);
            let write_control = std::fs::write(control.join("provider-write-test"), "blocked");
            if let Some(file) = &mut diagnostic {
                let _ = writeln!(file, "read_dir({control:?}) = {list_controls:?}");
                let _ = writeln!(file, "write provider control file = {write_control:?}");
            }
            assert_eq!(
                list_controls.err().map(|error| error.kind()),
                Some(io::ErrorKind::PermissionDenied),
                "the provider may not list the task control directory",
            );
            assert_eq!(
                write_control.err().map(|error| error.kind()),
                Some(io::ErrorKind::PermissionDenied),
                "the provider may not write task control files",
            );
            let marker = std::fs::write(temp.join("provider-marker"), "MXC_PROVIDER_READY");
            if let Some(file) = &mut diagnostic {
                let _ = writeln!(file, "write scratch marker = {marker:?}");
            }
            marker?;
            println!(r#"{{"MXC_PROVIDER_TEST_VALUE":"ready"}}"#);
            0
        },
        "tree" => {
            let mut child = Command::new(std::env::current_exe()?).args(["wait", "leaf"]).spawn()?;
            std::fs::write("tree.pid", child.id().to_string())?;
            assert!(child.wait()?.success());
            0
        },
        "wait" => {
            let name = &args[1];
            std::fs::write(format!("{name}.ready"), std::process::id().to_string())?;
            let deadline = Instant::now() + Duration::from_secs(140);
            while !Path::new(&format!("{name}.release")).exists() {
                assert!(Instant::now() < deadline, "host release timed out");
                std::thread::sleep(Duration::from_millis(25));
            }
            std::fs::write(format!("{name}.done"), "guest wrote after host release")?;
            0
        },
        // Publish the per-call routes AFT put in this process's environment, then
        // stay alive so the host can check them while the call is running.
        "secret-hold" => {
            let mut routes = String::new();
            for name in ["SSH_AUTH_SOCK", "GIT_CONFIG_COUNT", "GIT_ASKPASS", "SSH_ASKPASS"] {
                routes.push_str(&format!("{name}={}\n", std::env::var(name).unwrap_or_default()));
            }
            let count = std::env::var("GIT_CONFIG_COUNT").ok().and_then(|n| n.parse().ok()).unwrap_or(0u32);
            for index in 0..count {
                let get = |part: &str| std::env::var(format!("GIT_CONFIG_{part}_{index}")).unwrap_or_default();
                routes.push_str(&format!("{}={}\n", get("KEY"), get("VALUE")));
            }
            // The host polls for the final name, so it never reads half a file.
            std::fs::write("routes.partial", routes)?;
            std::fs::rename("routes.partial", "routes.txt")?;
            let mut child = Command::new(std::env::current_exe()?).args(["wait", &args[1]]).spawn()?;
            assert!(child.wait()?.success());
            0
        }
        "agent-request" => agent_request(args.get(1).map_or_else(
            || std::env::var("SSH_AUTH_SOCK").expect("the call has no agent pipe"),
            String::clone,
        ))?,
        "proxy-request" => proxy_request(&args[1])?,
        "pipe-serve" => pipe_serve(&args[1], &args[2])?,
        "ssh-startup" => ssh_startup(),
        _ => panic!("unknown MXC guest test mode"),
    };
    std::process::exit(code);
}

fn tempfile_changes_fixture() -> io::Result<std::path::PathBuf> {
    let folder = std::env::temp_dir();
    for name in ["overwrite.txt", "delete.txt", "move.txt"] {
        std::fs::write(folder.join(name), b"original")?;
    }
    Ok(folder)
}

fn file_changes(folder: &Path) -> i32 {
    let overwrite = folder.join("overwrite.txt");
    let delete = folder.join("delete.txt");
    let source = folder.join("move.txt");
    let destination = folder.join("moved.txt");
    let add = folder.join("added.txt");
    let mut failures = 0;
    for (operation, path, result) in [
        ("overwrite", &overwrite, std::fs::write(&overwrite, b"changed")),
        ("delete", &delete, std::fs::remove_file(&delete)),
        ("move", &source, std::fs::rename(&source, &destination)),
        ("add", &add, std::fs::write(&add, b"new")),
    ] {
        match result {
            Ok(()) => println!("{operation} OK"),
            Err(error) => {
                eprintln!("{operation} {}: {error}", path.display());
                failures += 1;
            }
        }
    }
    failures
}

/// Ask an ssh agent pipe to list keys and report what came back.
fn agent_request(pipe: String) -> io::Result<i32> {
    let mut agent = match std::fs::OpenOptions::new().read(true).write(true).open(pipe) {
        Ok(agent) => agent,
        Err(error) => {
            println!("PIPE_REFUSED {}", error.raw_os_error().unwrap_or(-1));
            return Ok(34);
        }
    };
    let request = [0, 0, 0, 1, 11];
    let mut reply = [0; 5];
    match agent.write_all(&request).and_then(|()| agent.read_exact(&mut reply)) {
        Ok(()) => println!("AGENT_REPLIED {}", reply[4]),
        Err(_) => println!("AGENT_CLOSED"),
    }
    Ok(0)
}

/// Send a CONNECT without credentials. Only an admitted caller gets a reply.
fn proxy_request(address: &str) -> io::Result<i32> {
    let mut proxy = TcpStream::connect(address)?;
    proxy.set_read_timeout(Some(Duration::from_secs(10)))?;
    let request = b"CONNECT localhost:443 HTTP/1.1\r\nHost: localhost:443\r\n\r\n";
    let mut reply = [0; 12];
    match proxy.write_all(request).and_then(|()| proxy.read_exact(&mut reply)) {
        Ok(()) => println!("PROXY_REPLIED {}", String::from_utf8_lossy(&reply)),
        Err(error) if matches!(error.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => return Err(error),
        Err(_) => println!("PROXY_CLOSED"),
    }
    Ok(0)
}

/// Try to serve the name of an existing pipe. If Windows allows it, answer every
/// client with [`IMPOSTER`] until the host releases this process, then ask the
/// same name for keys from inside this container.
fn pipe_serve(pipe: &str, name: &str) -> io::Result<i32> {
    use std::ffi::c_void;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateNamedPipeW(
            name: *const u16, open: u32, mode: u32, instances: u32, output: u32, input: u32,
            timeout: u32, security: *const c_void,
        ) -> *mut c_void;
        fn ConnectNamedPipe(pipe: *mut c_void, overlapped: *mut c_void) -> i32;
        fn DisconnectNamedPipe(pipe: *mut c_void) -> i32;
        fn FlushFileBuffers(pipe: *mut c_void) -> i32;
    }
    let wide = pipe.encode_utf16().chain([0]).collect::<Vec<_>>();
    // Duplex access and the same instance limit AFT uses. A different limit
    // would fail for a reason unrelated to access.
    let raw = unsafe { CreateNamedPipeW(wide.as_ptr(), 3, 0, 2, 4096, 4096, 0, std::ptr::null()) };
    if raw as isize == -1 {
        let code = io::Error::last_os_error().raw_os_error().unwrap_or(-1);
        println!("SERVE_REFUSED {code}");
        std::fs::write(format!("{name}.serving"), format!("refused {code}"))?;
        return Ok(35);
    }
    let server = std::fs::File::from(unsafe { OwnedHandle::from_raw_handle(raw) });
    std::thread::spawn(move || loop {
        let mut server = &server;
        unsafe { ConnectNamedPipe(server.as_raw_handle(), std::ptr::null_mut()) };
        let mut request = [0; 5];
        let _ = server.read_exact(&mut request);
        let _ = server.write_all(&[0, 0, 0, 1, IMPOSTER]);
        unsafe {
            FlushFileBuffers(server.as_raw_handle());
            DisconnectNamedPipe(server.as_raw_handle());
        }
    });
    std::fs::write(format!("{name}.serving"), "serving")?;
    let deadline = Instant::now() + Duration::from_secs(140);
    while !Path::new(&format!("{name}.release")).exists() {
        assert!(Instant::now() < deadline, "host release timed out");
        std::thread::sleep(Duration::from_millis(25));
    }
    println!("SERVED");
    let inside = Command::new(std::env::current_exe()?).args(["agent-request", pipe]).output()?;
    print!("FROM_INSIDE {}", String::from_utf8_lossy(&inside.stdout));
    Ok(0)
}

/// Repeat what the ssh client in Windows does before it reads its options, and
/// open the agent pipe the way it does. It can't report an early failure itself.
fn ssh_startup() -> i32 {
    use std::ffi::c_void;
    use std::os::windows::fs::OpenOptionsExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThreadId() -> u32;
        fn OpenThread(access: u32, inherit: i32, thread: u32) -> *mut c_void;
        fn GetCurrentProcess() -> *mut c_void;
    }
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(process: *mut c_void, access: u32, token: *mut *mut c_void) -> i32;
        fn GetTokenInformation(token: *mut c_void, class: u32, data: *mut c_void, size: u32, used: *mut u32) -> i32;
        fn LookupAccountSidW(
            system: *const u16, sid: *mut c_void, name: *mut u16, name_size: *mut u32,
            domain: *mut u16, domain_size: *mut u32, kind: *mut u32,
        ) -> i32;
    }
    let report = |step: &str, worked: bool| {
        let error = io::Error::last_os_error();
        if worked { println!("{step}: ok") } else { println!("{step}: {error}") }
    };
    println!("ProgramData: {:?}", std::env::var_os("ProgramData"));
    // THREAD_SET_CONTEXT and SYNCHRONIZE.
    let thread = unsafe { OpenThread(0x0010_0010, 0, GetCurrentThreadId()) };
    report("open own thread", !thread.is_null());
    let mut token = std::ptr::null_mut();
    // TOKEN_QUERY, then the TokenUser class.
    report("open own token", unsafe { OpenProcessToken(GetCurrentProcess(), 8, &mut token) } != 0);
    let mut user = [0u64; 32];
    let mut used = 0;
    let read = unsafe { GetTokenInformation(token, 1, user.as_mut_ptr().cast(), 256, &mut used) } != 0;
    report("read token user", read);
    if read {
        let (mut name, mut domain) = ([0u16; 257], [0u16; 257]);
        let (mut name_size, mut domain_size, mut kind) = (257, 257, 0);
        // TOKEN_USER starts with the pointer to the user's SID.
        let found = unsafe {
            LookupAccountSidW(
                std::ptr::null(), user[0] as *mut c_void, name.as_mut_ptr(), &mut name_size,
                domain.as_mut_ptr(), &mut domain_size, &mut kind,
            )
        } != 0;
        report("look up the user's account", found);
        println!("account type: {kind}");
    }
    println!("open NUL: {:?}", std::fs::OpenOptions::new().read(true).write(true).open("NUL").map(drop));
    if let Some(pipe) = std::env::var_os("SSH_AUTH_SOCK") {
        // No sharing, overlapped, and identification-level impersonation.
        let opened = std::fs::OpenOptions::new().read(true).write(true).share_mode(0)
            .custom_flags(0x4000_0000).security_qos_flags(0x0001_0000).open(pipe);
        println!("open agent pipe: {:?}", opened.map(drop));
    }
    0
}

/// A reply type no ssh agent uses.
const IMPOSTER: u8 = 99;

fn allocate() -> io::Result<i32> {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn VirtualAlloc(address: *mut c_void, size: usize, allocation: u32, protection: u32) -> *mut c_void;
        fn VirtualFree(address: *mut c_void, size: usize, free: u32) -> i32;
    }
    // Reserve and commit 192 MiB, above the 128 MiB bounded job control.
    let address = unsafe { VirtualAlloc(std::ptr::null_mut(), 192 * 1024 * 1024, 0x3000, 0x04) };
    if address.is_null() {
        let error = io::Error::last_os_error();
        if matches!(error.raw_os_error(), Some(8 | 14 | 1455 | 1816)) {
            println!("ALLOCATION_REFUSED");
            return Ok(33);
        }
        return Err(error);
    }
    if unsafe { VirtualFree(address, 0, 0x8000) } == 0 {
        return Err(io::Error::last_os_error());
    }
    println!("ALLOCATION_COMMITTED");
    Ok(0)
}
