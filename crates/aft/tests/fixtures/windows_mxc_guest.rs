//! Standalone workloads for Windows MXC. This binary must
//! not link the MXC SDK or depend on a shell to perform the checks.

use std::io::{self, Write};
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
            let deadline = Instant::now() + Duration::from_secs(45);
            while !Path::new(&format!("{name}.release")).exists() {
                assert!(Instant::now() < deadline, "host release timed out");
                std::thread::sleep(Duration::from_millis(25));
            }
            std::fs::write(format!("{name}.done"), "guest wrote after host release")?;
            0
        },
        _ => panic!("unknown MXC guest test mode"),
    };
    std::process::exit(code);
}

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
