use std::process::Command;
use std::time::Duration;

use super::*;

const CARD: &[u8] = include_bytes!("../../../../tests/fixtures/heic/card.heic");
const LARGE_CARD: &[u8] = include_bytes!("../../../../tests/fixtures/heic/card-large.heic");
const FIXTURE: &str = "process::scan::heic::tests::decoder_fixture";

#[test]
fn decoder_fixture() {
    let Some(parent) = std::env::var_os("AFT_HEIC_TEST_PARENT") else {
        return;
    };
    println!("aft document fixture");
    let code = run_entry(&[parent, "open".into()]);
    std::process::exit(if code == ExitCode::SUCCESS { 0 } else { 3 });
}

fn launch(mut command: Command, bytes: Vec<u8>, mode: Mode) -> io::Result<Option<Reply>> {
    command
        .args(["--exact", FIXTURE, "--nocapture"])
        .env("AFT_HEIC_TEST_PARENT", std::process::id().to_string());
    transport::run(
        command,
        bytes,
        mode,
        Instant::now() + Duration::from_secs(8),
        || true,
        true,
    )
}

#[test]
fn heic_decoder_proves_the_box_before_reading_any_picture() {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.env_clear();
    let result = launch(command, CARD.into(), Mode::Header);
    assert!(
        matches!(&result, Err(error) if error.kind() != io::ErrorKind::TimedOut),
        "an unconfined decoder should refuse before the handshake deadline"
    );
}

#[test]
fn heic_decoder_reads_bounded_pixels_but_not_a_cut_off_picture() {
    let sandboxed = |bytes, mode| {
        let exe = std::env::current_exe().unwrap();
        let (command, _home, _network) = transport::sandbox_command(&exe).unwrap();
        launch(command, bytes, mode).unwrap()
    };
    let header = sandboxed(CARD.into(), Mode::Header).expect("synthetic HEIC header");
    assert_eq!((header.header.width, header.header.height), (720, 480));
    assert!(header.pixels.is_none());
    let pixels = sandboxed(CARD.into(), Mode::Scan)
        .expect("ImageIO should decode the invented HEIC in the restricted profile")
        .pixels
        .unwrap();
    assert_eq!((pixels.width, pixels.height), (720, 480));
    assert!(!pixels.is_blank());
    assert!(pixels.gray[15] < 30, "upper-left marker should be dark");
    assert!(pixels.gray[500] > 230, "upper field should be light");
    assert!(sandboxed(CARD[..CARD.len() / 2].into(), Mode::Scan).is_none());

    let scaled = sandboxed(LARGE_CARD.into(), Mode::Media)
        .expect("ImageIO should decode a large HEIC as a thumbnail");
    assert_eq!((scaled.header.width, scaled.header.height), (1440, 960));
    let pixels = scaled.pixels.unwrap();
    assert_eq!((pixels.width, pixels.height), (1024, 683));
    assert!(!pixels.is_blank());
    assert!(sandboxed(LARGE_CARD[..LARGE_CARD.len() / 2].into(), Mode::Media).is_none());
}

#[test]
fn heic_decoder_rejects_bad_dimensions_and_short_rasters() {
    let reply = |width: u32, height: u32, orientation: u8, pixels: &[u8]| {
        let mut frame = vec![1, orientation];
        frame.extend(width.to_le_bytes());
        frame.extend(height.to_le_bytes());
        frame.extend(pixels);
        frame
    };
    assert!(
        transport::read_reply(reply(u32::MAX, u32::MAX, 1, &[]).as_slice(), Mode::Header).is_err()
    );
    assert!(transport::read_reply(reply(1, 1, 9, &[]).as_slice(), Mode::Header).is_err());
    assert!(
        transport::read_reply(reply(2, 3, 6, &[1, 2, 3, 4, 5]).as_slice(), Mode::Scan).is_err()
    );
    let valid = transport::read_reply(reply(2, 3, 6, &[1, 2, 3, 4, 5, 6]).as_slice(), Mode::Scan)
        .unwrap()
        .unwrap()
        .pixels
        .unwrap();
    assert_eq!((valid.width, valid.height), (3, 2));
}
