use super::*;

#[test]
fn shells_v1_output_masked_escape_terminator_never_emits_a_partial_escape() {
    let raw = "prefix\x1b]0;secret\x07suffix";
    let mut chunker = Chunker::new(0, 64, true);
    chunker.append(raw.as_bytes());
    let frame = chunker
        .next("stdout", true, 0, |from, to| {
            Ok::<_, ()>(
                raw[from as usize..to as usize]
                    .replace("secret\x07", crate::log_redact::SECRET_PLACEHOLDER),
            )
        })
        .unwrap()
        .unwrap();
    let OutputFrame::Chunk {
        offset,
        end_offset,
        text,
        ..
    } = frame
    else {
        panic!()
    };
    assert_eq!((offset, end_offset), (0, raw.len() as u64));
    assert!(text.contains("withheld"));
    assert!(!text.contains('\x1b'));
    assert!(!text.contains("secret"));
}

fn chunks(bytes: &[u8], keep: bool, max: usize) -> Vec<OutputFrame> {
    let mut chunker = Chunker::new(0, max, keep);
    chunker.append(bytes);
    let mut frames = Vec::new();
    while let Some(frame) = chunker
        .next("stdout", true, 0, |from, to| {
            Ok::<_, ()>(String::from_utf8_lossy(&bytes[from as usize..to as usize]).into_owned())
        })
        .unwrap()
    {
        frames.push(frame);
    }
    frames
}

fn text(frames: &[OutputFrame]) -> String {
    frames
        .iter()
        .map(|frame| match frame {
            OutputFrame::Chunk { text, .. } => text.as_str(),
            _ => panic!(),
        })
        .collect()
}

#[test]
fn shells_v1_output_utf8_escape_edges_and_exact_resume() {
    let raw = format!("{}€\x1b[32mgreen\x1b[0m", "x".repeat(61));
    let frames = chunks(raw.as_bytes(), true, 64);
    assert_eq!(text(&frames), raw);
    let OutputFrame::Chunk {
        offset,
        end_offset,
        text: first,
        ..
    } = &frames[0]
    else {
        panic!()
    };
    assert_eq!((*offset, *end_offset), (0, 64));
    assert!(first.ends_with('€'));
    let mut expected = 0;
    for frame in &frames {
        let OutputFrame::Chunk {
            offset,
            end_offset,
            text,
            ..
        } = frame
        else {
            panic!()
        };
        assert_eq!(*offset, expected);
        assert!(text.len() <= 64);
        expected = *end_offset;
    }
    assert_eq!(expected, raw.len() as u64);
    let resumed = chunks(&raw.as_bytes()[64..], true, 64);
    assert_eq!(format!("{first}{}", text(&resumed)), raw);
    assert_eq!(
        text(&chunks(raw.as_bytes(), false, 64)),
        format!("{}€green", "x".repeat(61))
    );
}

#[test]
fn shells_v1_output_oversized_complete_osc_is_dropped_without_losing_offsets() {
    let raw = format!("before\x1b]0;{}\x07after", "x".repeat(100));
    let frames = chunks(raw.as_bytes(), true, 64);
    assert_eq!(text(&frames), "beforeafter");
    assert!(
        matches!(frames.last().unwrap(), OutputFrame::Chunk { end_offset, .. } if *end_offset == raw.len() as u64)
    );
}

#[test]
fn shells_v1_output_unterminated_osc_closed_late_never_exposes_escape_bytes() {
    let raw = format!("\x1b]0;{}\x07after", "s".repeat(100));
    let mut chunker = Chunker::new(0, 64, true);
    chunker.append(&raw.as_bytes()[..70]);
    let first = chunker
        .next("stdout", false, 0, |_, _| {
            Ok::<_, ()>("must not mask dropped bytes".into())
        })
        .unwrap()
        .unwrap();
    assert!(
        matches!(first, OutputFrame::Chunk { offset:0, end_offset:70, ref text, .. } if text.is_empty())
    );
    chunker.append(&raw.as_bytes()[70..]);
    let last = chunker
        .next("stdout", true, 0, |from, to| {
            Ok::<_, ()>(raw[from as usize..to as usize].to_owned())
        })
        .unwrap()
        .unwrap();
    assert!(
        matches!(last, OutputFrame::Chunk { ref text, end_offset, .. } if text == "after" && end_offset == raw.len() as u64)
    );
}

#[test]
fn shells_v1_output_unterminated_escape_at_end_advances_raw_offset() {
    let frames = chunks(b"ok\x1b]unclosed", true, 64);
    assert_eq!(text(&frames), "ok");
    assert!(matches!(
        frames.last().unwrap(),
        OutputFrame::Chunk { end_offset: 12, .. }
    ));
}

#[test]
fn shells_v1_output_secret_straddling_arrivals_is_held_and_masked() {
    use std::ffi::OsStr;
    let secret = "fixture-opaque-value";
    let secrets = crate::log_redact::SecretValues::from_environment([(
        OsStr::new("TOKEN"),
        OsStr::new(secret),
    )]);
    let raw = format!("prefix {secret} suffix");
    let mut chunker = Chunker::new(0, 64, true);
    chunker.append(&raw.as_bytes()[..15]);
    let mask = |from: u64, to: u64| {
        let mut range = from as usize..to as usize;
        let text = secrets.redact_range(&raw, Some(&mut range));
        Ok::<_, ()>(text[range].to_owned())
    };
    assert!(chunker
        .next("stdout", false, secrets.longest_value_len(), mask)
        .unwrap()
        .is_none());
    chunker.append(&raw.as_bytes()[15..]);
    let mut frames = Vec::new();
    while let Some(frame) = chunker
        .next("stdout", true, secrets.longest_value_len(), mask)
        .unwrap()
    {
        frames.push(frame);
    }
    assert_eq!(
        text(&frames),
        format!("prefix {} suffix", crate::log_redact::SECRET_PLACEHOLDER)
    );
    assert!(!text(&frames).contains(secret));
}

#[test]
fn shells_v1_output_default_backfill_is_last_64k_per_stream() {
    assert_eq!(backfill_start(100_000, None), 100_000 - 65_536);
    assert_eq!(backfill_start(100_000, Some(12)), 12);
    assert_eq!(backfill_start(7, None), 0);
}

#[test]
fn shells_v1_output_secret_crossing_chunk_limit_never_appears() {
    use std::ffi::OsStr;
    let secret = "fixture-opaque-secret-value";
    let secrets = crate::log_redact::SecretValues::from_environment([(
        OsStr::new("TOKEN"),
        OsStr::new(secret),
    )]);
    let raw = format!("{}{secret} suffix", "x".repeat(61));
    let mut chunker = Chunker::new(0, 64, true);
    chunker.append(raw.as_bytes());
    let mut frames = Vec::new();
    while let Some(frame) = chunker
        .next("stdout", true, secrets.longest_value_len(), |from, to| {
            let mut range = from as usize..to as usize;
            let masked = secrets.redact_range(&raw, Some(&mut range));
            Ok::<_, ()>(masked[range].to_owned())
        })
        .unwrap()
    {
        frames.push(frame);
    }
    assert!(frames.len() > 1);
    assert_eq!(
        text(&frames),
        format!(
            "{}{} suffix",
            "x".repeat(61),
            crate::log_redact::SECRET_PLACEHOLDER
        )
    );
}
