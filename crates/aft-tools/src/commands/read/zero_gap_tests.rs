use super::*;
use serde_json::json;

fn request(params: Value) -> RawRequest {
    RawRequest {
        command: "read".to_string(),
        params,
        ..serde_json::from_value(json!({"id":"zero-gap", "command":"read"})).unwrap()
    }
}

#[test]
fn zero_gap_reads_preserve_line_windows_and_byte_size() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("output.log");
    let mut bytes = vec![0; 1_503];
    bytes.extend_from_slice(b"first\nsecond");
    bytes.extend([0; 16]);
    bytes.extend_from_slice(b" line\n");
    bytes.extend([0; 22]);
    bytes.extend_from_slice(b"\nlast");
    fs::write(&path, &bytes).unwrap();
    let translate = crate::subc_translate::subc_translate_owned(
        "read",
        json!({"path":path,"offset":2,"limit":2}),
        temp.path(),
    )
    .unwrap();
    for (params, content, end) in [
        (json!({}), "1: [1,503 zero bytes]first\n2: second[16 zero bytes] line\n3: [22 zero bytes]\n4: last\n", 4),
        (json!({"start_line":1,"end_line":2}), "1: [1,503 zero bytes]first\n2: second[16 zero bytes] line\n", 2),
        (json!({"start_line":4}), "4: last\n", 4),
        (Value::Object(translate.args), "2: second[16 zero bytes] line\n3: [22 zero bytes]\n", 3),
    ] {
        let req = request(params);
        let ordinary = handle_text_or_binary_read(&req, &path, bytes.len() as u64, false, &mut None);
        let registered = registered::read(&req, bytes.as_slice()).unwrap();
        for reply in [ordinary, registered] {
            assert_eq!(reply.data["content"], content, "{reply:?}");
            assert_eq!(reply.data["end_line"], end);
            assert_eq!(reply.data["complete"], true);
            assert_eq!(reply.data["byte_size"], bytes.len());
            if end == 4 {
                assert_eq!(reply.data["total_lines"], 4);
            }
        }
    }
}

#[test]
fn zero_gap_reads_mark_runs_beyond_the_sniff_and_across_buffers() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("output.log");
    // Every earlier line is ten bytes. Put the gap over the 16 KiB streaming
    // boundary, well beyond the range reader's initial sample.
    let start = 1_639;
    let mut bytes = b"preceding\n".repeat(start - 1);
    bytes.extend_from_slice(b"a");
    bytes.extend([0; 1_503]);
    bytes.extend_from_slice(b"b\n");
    fs::write(&path, &bytes).unwrap();
    let req = request(json!({"start_line":start,"limit":1}));
    let expected = "1639: a[1,503 zero bytes]b\n";
    let response = handle_text_or_binary_read(&req, &path, bytes.len() as u64, false, &mut None);
    assert_eq!(response.data["content"], expected);
    assert_eq!(response.data["total_lines"], start);
    let response = handle_text_or_binary_read(
        &request(json!({})),
        &path,
        bytes.len() as u64,
        false,
        &mut None,
    );
    assert!(response.data["content"]
        .as_str()
        .unwrap()
        .ends_with(expected));

    bytes.extend_from_slice(b"a\0b\n");
    fs::write(&path, &bytes).unwrap();
    let selected = handle_text_or_binary_read(&req, &path, bytes.len() as u64, false, &mut None);
    assert_eq!(
        selected.data["content"], expected,
        "do not read past the selected window"
    );
    let req = request(json!({"start_line":start,"limit":2}));
    let selected = handle_text_or_binary_read(&req, &path, bytes.len() as u64, false, &mut None);
    assert_eq!(selected.data["content"], format!("{expected}1640: a\0b\n"));
}

#[test]
fn zero_gap_reads_mark_cut_utf8_on_either_edge() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("output.log");
    let gap = [0; 16];
    for (before, after, expected) in [
        (
            &b"before\xe2\x80"[..],
            &b"after\n"[..],
            "1: before�[16 zero bytes]after\n",
        ),
        (
            b"before",
            b"\x86\x92after\n",
            "1: before[16 zero bytes]�after\n",
        ),
        (b"\xc3", b"\xa9\n", "1: �[16 zero bytes]�\n"),
    ] {
        let bytes = [before, &gap, after].concat();
        fs::write(&path, &bytes).unwrap();
        for req in [request(json!({})), request(json!({"limit":1}))] {
            let reply =
                handle_text_or_binary_read(&req, &path, bytes.len() as u64, false, &mut None);
            assert_eq!(reply.data["content"], expected, "{reply:?}");
            let reply = registered::read(&req, bytes.as_slice()).unwrap();
            assert_eq!(reply.data["content"], expected, "{reply:?}");
        }
    }
    let bytes = [&b"before"[..], &gap, b"ab\xffafter\n"].concat();
    fs::write(&path, &bytes).unwrap();
    let reply = handle_text_or_binary_read(
        &request(json!({})),
        &path,
        bytes.len() as u64,
        false,
        &mut None,
    );
    assert_eq!(reply.data["binary"], true);
}

#[test]
fn zero_gap_marks_count_toward_the_output_byte_limit() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("output.log");
    let text = ("a".repeat(1_700) + "\n").repeat(30) + &"b".repeat(45);
    let req = request(json!({}));
    fs::write(&path, &text).unwrap();
    let exact = handle_text_or_binary_read(&req, &path, text.len() as u64, false, &mut None);
    assert_eq!(exact.data["complete"], true);
    let bytes = [vec![0; 16], text.into_bytes()].concat();
    fs::write(&path, &bytes).unwrap();
    for reply in [
        handle_text_or_binary_read(&req, &path, bytes.len() as u64, false, &mut None),
        registered::read(&req, bytes.as_slice()).unwrap(),
    ] {
        assert_eq!(reply.data["complete"], false);
        assert_eq!(reply.data["end_line"], 30);
        assert_eq!(reply.data["total_lines"], 31);
        assert!(reply.data["content"]
            .as_str()
            .unwrap()
            .contains("1: [16 zero bytes]"));
    }
}

#[cfg(unix)]
#[test]
fn zero_gap_beyond_the_input_ceiling_stays_binary() {
    use std::io::Write;

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("sparse.log");
    let mut file = fs::File::create(&path).unwrap();
    let hole = 3 * 1024 * 1024 * 1024;
    file.set_len(hole).unwrap();
    file.seek(SeekFrom::Start(hole)).unwrap();
    file.write_all(b"some text\n").unwrap();
    let size = file.metadata().unwrap().len();
    let req = request(json!({"limit":1}));
    for reply in [
        handle_text_or_binary_read(&req, &path, size, false, &mut None),
        registered::read_with_capture(
            &req,
            fs::File::open(&path).unwrap(),
            Some(size),
            &mut None,
            None,
        )
        .unwrap(),
    ] {
        assert_eq!(reply.data["binary"], true);
        assert_eq!(reply.data["byte_size"], size);
    }
}
