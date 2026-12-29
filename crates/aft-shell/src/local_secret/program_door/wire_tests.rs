use super::*;
use std::os::fd::AsFd;

fn environment(entries: &[(&str, &str)]) -> Environment {
    entries
        .iter()
        .map(|(name, value)| ((*name).into(), (*value).into()))
        .collect()
}

#[test]
fn wire_preserves_bytes_and_sends_only_allowed_values() {
    let start = environment(&[
        ("LANG", "C"),
        ("TERM", "xterm"),
        ("VERCEL_TOKEN", "old-token"),
        ("PATH", "/bin"),
    ]);
    let mut current = environment(&[
        ("LANG", "C"),
        ("TERM", ""),
        ("VERCEL_TOKEN", "new-token"),
        ("NODE_OPTIONS", "not-for-the-wire"),
    ]);
    let non_utf8 = OsString::from_vec(vec![b'x', 0xFE]);
    current.insert(non_utf8.clone(), "secret".into());
    let raw_arg = OsString::from_vec(vec![0xFF, b'\n']);
    let raw_folder = OsString::from_vec(vec![b'/', 0xFE]);
    let request = Request::new(
        "vercel".into(),
        vec![raw_arg.clone()],
        raw_folder.clone(),
        &start,
        &current,
    );
    let encoded = frame(&request).unwrap();
    let packet: serde_json::Value = serde_json::from_slice(&encoded[HEADER..]).unwrap();
    assert_eq!(
        packet["environment"],
        serde_json::json!([
            {"state": "set", "name": STANDARD.encode("NODE_OPTIONS")},
            {"state": "value", "name": STANDARD.encode("TERM"), "value": ""},
            {"state": "set", "name": STANDARD.encode("VERCEL_TOKEN")},
            {"state": "set", "name": STANDARD.encode(non_utf8.as_bytes())},
            {"state": "removed", "name": STANDARD.encode("PATH")},
        ])
    );
    let mut request: Request = serde_json::from_value(packet).unwrap();
    assert!(request.valid());
    assert_eq!(request.arguments().next(), Some(raw_arg.as_os_str()));
    assert_eq!(request.working_directory(), Path::new(&raw_folder));
    assert!(request.changed_names().any(|name| name == non_utf8));
    let filtered = request.refilter(&start);
    assert_eq!(filtered.get(OsStr::new("LANG")), Some(&Some("C".into())));
    assert_eq!(filtered.get(OsStr::new("TERM")), Some(&Some("".into())));
    assert_eq!(filtered.get(OsStr::new("VERCEL_TOKEN")), Some(&None));
    assert_eq!(filtered.get(OsStr::new("PATH")), None);
}

#[test]
fn server_refilters_against_its_own_environment_and_row() {
    let start = environment(&[
        ("AWS_REGION", "west"),
        ("AWS_ACCESS_KEY_ID", "saved-secret"),
        ("LANG", "C"),
    ]);
    let current = environment(&[
        ("AWS_PROFILE", "staging"),
        ("AWS_CONFIG_FILE", "/closed/config"),
        ("AWS_REGION", "west"),
        ("LANG", "C"),
    ]);
    let mut request = Request::new("aws".into(), vec![], "/project".into(), &start, &current);
    // A forged wire message tries to pass a secret value and a startup hook.
    for (name, value) in [
        ("AWS_ACCESS_KEY_ID", "forged-secret"),
        ("BASH_ENV", "/tmp/hook"),
    ] {
        request.environment.retain(|change| change.name() != name);
        request.environment.push(Change::Value {
            name: Bytes(name.into()),
            value: Bytes(value.into()),
        });
    }
    let filtered = request.refilter(&start);
    for (name, value) in [
        ("AWS_REGION", "west"),
        ("AWS_PROFILE", "staging"),
        ("AWS_CONFIG_FILE", "/closed/config"),
    ] {
        assert_eq!(filtered.get(OsStr::new(name)), Some(&Some(value.into())));
    }
    for name in ["AWS_ACCESS_KEY_ID", "BASH_ENV"] {
        assert_eq!(filtered.get(OsStr::new(name)), Some(&None));
        assert!(request
            .environment
            .iter()
            .any(|change| matches!(change, Change::Set { name: Bytes(key) } if key == name)));
    }
}

#[test]
fn request_and_replies_share_exact_wire_bound() {
    // The string's two JSON quotes plus the uint32 length prefix use six bytes.
    let data = "x".repeat(MAX_FRAME - HEADER - 2);
    assert_eq!(frame(&data).unwrap().len(), MAX_FRAME);
    assert!(matches!(frame(&(data + "x")), Err(Stop::TooLong)));
    assert_eq!(
        body_length(((MAX_FRAME - HEADER) as u32).to_be_bytes()),
        Some(MAX_FRAME - HEADER)
    );
    assert_eq!(
        body_length(((MAX_FRAME - HEADER + 1) as u32).to_be_bytes()),
        None
    );
}

#[test]
fn replies_round_trip_for_each_later_outcome() {
    for expected in [
        Reply::Received,
        Reply::RunInside,
        Reply::Declined {
            line: "example".into(),
        },
        Reply::Refused {
            reason: Stop::TooLong,
        },
        Reply::Started {
            shown_call: None,
            notices: vec![],
        },
        Reply::Ended {
            result: End::Exit { code: 11 },
        },
        Reply::Ended {
            result: End::Signal { signal: 13 },
        },
        Reply::Ended {
            result: End::SudoInputNotPassed {
                line: "example".into(),
            },
        },
    ] {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        writer.write_all(&reply_frame(&expected).unwrap()).unwrap();
        assert_eq!(read_reply(&reader).unwrap(), expected);
    }
}

#[test]
fn writer_places_four_descriptors_on_the_first_byte_only() {
    let (reader, writer) = UnixStream::pair().unwrap();
    let (stdin, _stdin_peer) = UnixStream::pair().unwrap();
    let (stdout, _stdout_peer) = UnixStream::pair().unwrap();
    let (stderr, _stderr_peer) = UnixStream::pair().unwrap();
    let folder = std::fs::File::open(".").unwrap();
    let request = Request::new(
        "sudo".into(),
        vec!["show".into()],
        "/project".into(),
        &Environment::new(),
        &Environment::new(),
    );
    write_request(
        &writer,
        &request,
        [
            stdin.as_fd(),
            stdout.as_fd(),
            stderr.as_fd(),
            folder.as_fd(),
        ],
    )
    .unwrap();

    let mut header = [0; HEADER];
    let first =
        super::super::super::ancillary::receive(reader.as_raw_fd(), &mut header[..1]).unwrap();
    assert!(!first.truncated);
    assert_eq!(first.bytes, 1);
    assert_eq!(first.descriptors.len(), 4);
    let mut reader = &reader;
    reader.read_exact(&mut header[1..]).unwrap();
    let mut body = vec![0; body_length(header).unwrap()];
    reader.read_exact(&mut body).unwrap();
    let request: Request = serde_json::from_slice(&body).unwrap();
    assert!(request.valid());
    assert_eq!(request.arguments().next(), Some(OsStr::new("show")));
}
