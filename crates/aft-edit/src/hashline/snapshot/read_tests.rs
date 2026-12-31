//! A read renders straight from the file's bytes and makes records only of the
//! lines it shows. These tests compare it with a plain rendering that first
//! makes a record of every requested line.

use super::*;
use crate::hashline::oracle::xxhash32::NORMALIZATION_CALLS;
use crate::hashline::scan::RECORDS_BUILT;

const PATH: &str = "dir/file.txt";

fn selected_lines(selection: &ReadSelection, total_lines: usize) -> BTreeSet<usize> {
    (1..=total_lines)
        .filter(|line| match selection {
            ReadSelection::WholeFile => true,
            ReadSelection::Range { start, end } => *start > 0 && (*start..=*end).contains(line),
            ReadSelection::Lines(lines) => lines.contains(line),
            ReadSelection::Head(lines) => line <= lines,
            ReadSelection::Tail(lines) => total_lines - line < *lines,
        })
        .collect()
}

/// The size of one line's text in a JSON string, its line ending included.
fn json_text_bytes(record: &RawLineRecord) -> usize {
    let text = String::from_utf8(record.to_bytes()).unwrap();
    serde_json::to_string(&text).unwrap().len() - 2
}

/// The rendering of `snapshot` that tries every row, without any shortcut.
fn plain_tagged(snapshot: &Snapshot, options: RenderOptions) -> TaggedRendering {
    let mut text = format!("[{PATH}#{}]\n", snapshot.tag);
    let body_limit = read_body_limit(options, text.len(), snapshot.total_lines);
    let row_limit = read_row_limit(options, 1);
    let mut rendered_lines = BTreeSet::new();
    let mut display_truncated_lines = BTreeSet::new();
    let mut elided = Vec::new();
    let (mut body_bytes, mut raw_bytes) = (0, 0);
    let (mut raw_text_truncated, mut cut_by_lines, mut stopped) = (false, false, false);
    for (&line, record) in &snapshot.records {
        if stopped {
            elided.push(line);
            continue;
        }
        if rendered_lines.len() >= row_limit {
            cut_by_lines = elided.is_empty();
            stopped = true;
            elided.push(line);
            continue;
        }
        if let Some(limit) = options.max_raw_text_json_bytes {
            if raw_bytes + json_text_bytes(record) > limit {
                raw_text_truncated = true;
                stopped = true;
                elided.push(line);
                continue;
            }
        }
        let content = String::from_utf8_lossy(&record.content);
        let (display, was_truncated) = truncate_display_line(&content, options.max_line_length);
        let row = format!("{line}:{display}\n");
        if body_bytes + row.len() > body_limit {
            stopped = options.max_raw_text_json_bytes.is_some();
            elided.push(line);
            continue;
        }
        body_bytes += row.len();
        raw_bytes += json_text_bytes(record);
        text.push_str(&row);
        rendered_lines.insert(line);
        if was_truncated {
            display_truncated_lines.insert(line);
        }
    }
    let elided_range = plain_elision(&mut text, &elided, cut_by_lines, options);
    TaggedRendering {
        text,
        requested_path: PATH.into(),
        tag: snapshot.tag.clone(),
        seen_lines: rendered_lines.clone(),
        rendered_lines,
        elided_range,
        display_truncated_lines,
        raw_text_truncated,
    }
}

fn plain_tagless(snapshot: &Snapshot, options: RenderOptions) -> TaglessRendering {
    let mut text = String::new();
    let body_limit = read_body_limit(options, 0, snapshot.total_lines);
    let row_limit = read_row_limit(options, 0);
    let mut rendered_lines = BTreeSet::new();
    let mut elided = Vec::new();
    let mut cut_by_lines = false;
    for (&line, record) in &snapshot.records {
        let row = format!("{line}: {}\n", String::from_utf8_lossy(&record.content));
        if rendered_lines.len() >= row_limit {
            cut_by_lines |= elided.is_empty();
            elided.push(line);
        } else if text.len() + row.len() > body_limit {
            elided.push(line);
        } else {
            text.push_str(&row);
            rendered_lines.insert(line);
        }
    }
    let elided_range = plain_elision(&mut text, &elided, cut_by_lines, options);
    TaglessRendering {
        text,
        requested_path: PATH.into(),
        rendered_lines,
        elided_range,
    }
}

fn plain_elision(
    text: &mut String,
    elided: &[usize],
    cut_by_lines: bool,
    options: RenderOptions,
) -> Option<LineRange> {
    let (&start, &end) = (elided.first()?, elided.last()?);
    text.push_str(&elision_notice_for(options, cut_by_lines, start, end));
    Some(LineRange::new(start, end))
}

/// What a read gives when every selected line gets a record first.
fn plain_capture(
    bytes: &[u8],
    selection: &ReadSelection,
    options: RenderOptions,
    write_eligible: bool,
) -> ReadPublication {
    let scanned = scan_bytes_with_request(bytes, selection.scan_request())
        .snapshot
        .unwrap();
    let selected = selected_lines(selection, scanned.total_lines);
    let requested = snapshot_for_lines(&scanned, &selected);
    let reason = if !write_eligible {
        UntaggableReason::ReadOnly
    } else if !selected.is_empty() || *selection == ReadSelection::WholeFile {
        let rendering = plain_tagged(&requested, options);
        let mut snapshot = snapshot_for_lines(&requested, &rendering.rendered_lines);
        // The store keeps the only copy of the normalized bytes.
        snapshot.normalized_bytes.clear();
        return ReadPublication::Tagged {
            snapshot,
            rendering,
        };
    } else if bytes.is_empty() {
        UntaggableReason::EmptyRange
    } else {
        UntaggableReason::BeyondEof
    };
    ReadPublication::Tagless {
        rendering: plain_tagless(&requested, options),
        reason,
    }
}

fn capture(
    bytes: &[u8],
    selection: &ReadSelection,
    options: RenderOptions,
    write_eligible: bool,
) -> ReadPublication {
    capture_text_bytes(
        &mut SnapshotStore::new(),
        Path::new("/virtual/read-tests.txt"),
        PATH.into(),
        selection.clone(),
        options,
        bytes,
        write_eligible,
        None,
    )
}

#[test]
fn a_read_shows_and_sees_what_a_record_of_every_line_would_give() {
    let short_lines: String = (1..=1_050).map(|line| format!("{}\n", line % 7)).collect();
    let long = "x".repeat(200);
    let files = [
        String::new(),
        "\n".into(),
        "only".into(),
        "one\r\ntwo\nthree \t\r\n\r\nfour\rstill four\r\nlast\r".into(),
        // After a line that doesn't fit, shorter ones still do.
        format!("a\n{long}\nb\r\n{long}{long}\r\nc\n\nd\n{long}"),
        format!("{}\n\"quoted\"\t\nplain\n", "é".repeat(30)),
        short_lines,
    ];
    let selections = [
        ReadSelection::WholeFile,
        ReadSelection::range(1, 1_000_000),
        ReadSelection::range(3, usize::MAX),
        ReadSelection::range(2, 4),
        ReadSelection::range(0, 3),
        ReadSelection::range(4, 2),
        ReadSelection::range(5_000, 6_000),
        ReadSelection::lines([0, 2, 3, 5, 900, 9_000]),
        ReadSelection::lines([9_000]),
        ReadSelection::lines([]),
        ReadSelection::head(0),
        ReadSelection::head(3),
        ReadSelection::head(2_000),
        ReadSelection::tail(0),
        ReadSelection::tail(2),
        ReadSelection::tail(2_000),
    ];
    let mut options = vec![RenderOptions::default()];
    for max_output_bytes in [0, 23, 60, 230, 4_000] {
        for max_raw_text_json_bytes in [None, Some(60)] {
            for (reserved_lines, max_line_length) in [(0, 10), (0, 2_000), (4, 40)] {
                options.push(RenderOptions {
                    max_output_bytes,
                    max_line_length,
                    max_raw_text_json_bytes,
                    max_output_lines: 20,
                    reserved_lines,
                    ..RenderOptions::default()
                });
            }
        }
    }
    let (mut tagged, mut elided) = (0, 0);
    for bytes in &files {
        for selection in &selections {
            for options in &options {
                for write_eligible in [true, false] {
                    let bytes = bytes.as_bytes();
                    let read = capture(bytes, selection, *options, write_eligible);
                    assert_eq!(
                        read,
                        plain_capture(bytes, selection, *options, write_eligible),
                        "{selection:?} {options:?} of {:?}",
                        String::from_utf8_lossy(&bytes[..bytes.len().min(80)])
                    );
                    if let Some(rendering) = read.tagged_rendering() {
                        tagged += 1;
                        elided += usize::from(rendering.elided_range.is_some());
                    }
                }
            }
        }
    }
    assert!(elided > 100 && tagged > elided, "{tagged} {elided}");
}

#[test]
fn a_broad_read_makes_records_only_of_the_lines_it_shows() {
    const LINES: usize = 200_000;
    for (ending, expected_terminator) in
        [("\n", TerminatorKind::Lf), ("\r\n", TerminatorKind::CrLf)]
    {
        let bytes = format!("abc{ending}").repeat(LINES);
        // The limits of a normal read, and those without a line limit.
        let read_limits = RenderOptions {
            reserved_bytes: 10 * 1024,
            reserved_lines: 100,
            ..RenderOptions::default()
        };
        for (selection, options, shown) in [
            (
                ReadSelection::range(1, 1_000_000),
                read_limits,
                1_000..=2_000,
            ),
            (
                ReadSelection::WholeFile,
                RenderOptions::default(),
                2_000..=10_000,
            ),
            (ReadSelection::tail(10), read_limits, 10..=10),
        ] {
            RECORDS_BUILT.with(|count| count.set(0));
            ROWS_FORMATTED.with(|count| count.set(0));
            NORMALIZATION_CALLS.with(|count| count.set(0));
            let read = capture(bytes.as_bytes(), &selection, options, true);
            let records = RECORDS_BUILT.with(|count| count.get());
            let formatted = ROWS_FORMATTED.with(|count| count.get());
            let normalized = NORMALIZATION_CALLS.with(|count| count.get());

            let ReadPublication::Tagged {
                snapshot,
                rendering,
            } = read
            else {
                panic!("expected a tagged read of {selection:?}");
            };
            assert_eq!(snapshot.total_lines, LINES);
            assert_eq!(snapshot.coverage.seen_lines, rendering.rendered_lines);
            let last = *rendering.rendered_lines.last().unwrap();
            let record = RawLineRecord {
                content: b"abc".to_vec(),
                terminator: expected_terminator,
            };
            assert_eq!(snapshot.raw_record(last), Some(&record));
            let lines = rendering.rendered_lines.len();
            assert!(shown.contains(&lines), "{selection:?} shows {lines}");
            assert_eq!(records, lines, "records made for {selection:?}");
            assert_eq!(formatted, lines, "rows formatted for {selection:?}");
            assert_eq!(normalized, 1, "whole-file passes for the tag");
        }
    }
}
