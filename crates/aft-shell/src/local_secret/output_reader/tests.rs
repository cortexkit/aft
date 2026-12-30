use super::*;
use std::fs::{self, OpenOptions};
use std::thread;

const FIRST_ID: &str = "00000000000000000000000000000001";
const NEXT_ID: &str = "00000000000000000000000000000002";
const FIRST: &[u8] = b"first-password-for-capture";
const NEXT: &[u8] = b"later-password-for-capture";

#[test]
fn output_reader_keeps_masking_both_pipes_after_control_owner_leaves() {
    let dir = tempfile::tempdir().unwrap();
    let stdout = dir.path().join("stdout");
    let stderr = dir.path().join("stderr");
    let marker = dir.path().join("reader");
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&marker)
        .unwrap();
    let probe = File::open(marker).unwrap();
    let outputs = [
        File::create(&stdout).unwrap(),
        File::create(&stderr).unwrap(),
    ];
    let [(out, mut write_out), (err, mut write_err)] =
        crate::process_spawn::with_spawn_lock(|_| {
            [
                super::super::scrub::output_pipe().unwrap(),
                super::super::scrub::output_pipe().unwrap(),
            ]
        });
    let (parent, peer) = UnixDatagram::pair().unwrap();
    let worker = thread::spawn(move || {
        let (result, _, largest) = crate::test_allocations::count_bytes_and_largest(|| {
            run([out, err], outputs, lock, peer)
        });
        result.unwrap();
        largest
    });
    let mut control = Control::ready(parent, || Ok(false)).unwrap();
    control.install(FIRST_ID, FIRST).unwrap();
    write_out.write_all(FIRST).unwrap();
    // Both existing streams must have installed the new mask before release.
    control.install(NEXT_ID, NEXT).unwrap();
    drop(control);

    const SIZE: usize = 2 * 1024 * 1024;
    for _ in 0..SIZE / 4096 {
        write_out.write_all(&[b'.'; 4096]).unwrap();
    }
    write_out.write_all(NEXT).unwrap();
    write_err.write_all(&NEXT[..7]).unwrap();
    write_err.write_all(&NEXT[7..]).unwrap();
    // A descendant can retain its own copy even after the original exits.
    let last_writer = write_err.try_clone().unwrap();
    drop((write_out, write_err));
    assert_eq!(
        status(&probe).unwrap(),
        ReaderStatus::Active { withheld: false }
    );
    drop(last_writer);
    let largest = worker.join().unwrap();
    assert!(
        largest < 128 * 1024,
        "reader allocated {largest} bytes at once for streamed output"
    );
    // A command that a parallel test starts just now can hold a copy of the lock
    // until it runs its program.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while status(&probe).unwrap() == (ReaderStatus::Active { withheld: false })
        && std::time::Instant::now() < deadline
    {
        thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(
        status(&probe).unwrap(),
        ReaderStatus::Complete { withheld: false }
    );

    let actual = fs::read(stdout).unwrap();
    let prefix = format!("{{{{ck-secret:local-{FIRST_ID}}}}}");
    let suffix = format!("{{{{ck-secret:local-{NEXT_ID}}}}}");
    assert_eq!(&actual[..prefix.len()], prefix.as_bytes());
    assert_eq!(actual.len(), prefix.len() + SIZE + suffix.len());
    assert!(actual[prefix.len()..prefix.len() + SIZE]
        .iter()
        .all(|b| *b == b'.'));
    assert_eq!(&actual[prefix.len() + SIZE..], suffix.as_bytes());
    assert_eq!(fs::read(stderr).unwrap(), suffix.as_bytes());
}

#[test]
fn output_reader_does_not_accept_an_acknowledgment_after_timeout() {
    let (parent, peer) = UnixDatagram::pair().unwrap();
    peer.send(READY).unwrap();
    let mut control = Control::ready(parent, || Ok(false)).unwrap();
    let start = Instant::now();
    assert!(control.install(FIRST_ID, FIRST).is_err());
    assert!(start.elapsed() < START_LIMIT);
    let _ = peer.send(INSTALLED);
    assert!(control.install(NEXT_ID, NEXT).is_err());
}

#[test]
fn output_reader_that_ends_at_its_start_is_noticed_at_once() {
    let (parent, peer) = UnixDatagram::pair().unwrap();
    let start = Instant::now();
    let error = Control::ready(parent, || Ok(true)).err().unwrap();
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(error.to_string().contains("ended"), "{error}");
    drop(peer);

    // It said that it's ready and ended right after.
    let (parent, peer) = UnixDatagram::pair().unwrap();
    peer.send(READY).unwrap();
    assert!(Control::ready(parent, || Ok(true)).is_ok());
}
