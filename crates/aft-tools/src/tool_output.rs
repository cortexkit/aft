//! The final text budget is shared by every transport, not imposed by the host.

#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;

use crate::context::AppContext;
pub(crate) use crate::output_store::OutputScope;
#[cfg(test)]
use crate::output_store::SAVED_FILE_LIMIT;
use crate::protocol::Response;
#[cfg(test)]
pub(crate) use aft_engine::test_bridge::search_misc::cleanup_expired;

/// Maximum size in bytes of rendered tool text before saving the full output separately.
pub const TEXT_LIMIT: usize = 50 * 1024;
/// Maximum number of lines of rendered tool text. A line ends at `\n` (so
/// `\r\n` is one ending), and a final line without one still counts.
pub const LINE_LIMIT: usize = 2000;
/// Existing list producers reserve 10 KiB for their envelope, disclosures,
/// reminders and status bar rather than spending the final transport budget.
pub(crate) const LIST_BODY_BYTES: usize = TEXT_LIMIT - 10 * 1024;
/// The line budget beside [`LIST_BODY_BYTES`]: list producers leave the same
/// fifth of [`LINE_LIMIT`] for their envelope, reminders and status bar.
pub(crate) const LIST_BODY_LINES: usize = LINE_LIMIT - 400;

/// Bound text inside one structured record without cutting any records or
/// changing rendered text. Only changed fields gain a length and cut flag.
pub(crate) fn bounded_record_field(
    row: &mut serde_json::Value,
    key: &str,
    metadata_prefix: &str,
    text: &str,
    max_bytes: usize,
) {
    if text.len() <= max_bytes {
        row[key] = serde_json::Value::from(text);
        return;
    }
    let capacity = max_bytes - '…'.len_utf8();
    let end = aft_base::text_boundary::preserve_token_boundaries(
        text.as_bytes(),
        0..text.floor_char_boundary(capacity),
        capacity,
    )
    .end;
    row[key] = serde_json::json!(format!("{}…", &text[..end]));
    row[format!("{metadata_prefix}_original_bytes")] = serde_json::json!(text.len());
    row[format!("{metadata_prefix}_truncated")] = serde_json::Value::Bool(true);
}
const CUT_TRAILER: &str = "[output cut at 50 KB of <total> KB; full result saved to <path><hint>]";
// Agents see this trailer, and the project owner approved its exact wording;
// keep it byte-identical, and get the owner's approval before changing it.
const SAVE_FAILED_TRAILER: &str =
    "[output cut at 50 KB of <total> KB; the full result could not be saved: <reason>]";
// The trailers for a cut made by the line limit rather than the byte limit.
// This wording is proposed and awaits the project owner's approval.
const LINE_CUT_TRAILER: &str =
    "[output cut at 2,000 lines of <total> lines; full result saved to <path><hint>]";
const LINE_SAVE_FAILED_TRAILER: &str =
    "[output cut at 2,000 lines of <total> lines; the full result could not be saved: <reason>]";

/// Number of lines in `text` as [`LINE_LIMIT`] counts them.
pub(crate) fn line_count(text: &str) -> usize {
    newline_count(text) + usize::from(!text.is_empty() && !text.ends_with('\n'))
}

/// Whether rendered `text` is over either limit, so [`cap_with_scope`] would
/// change it.
pub fn exceeds_limits(text: &str) -> bool {
    text.len() > TEXT_LIMIT || line_count(text) > LINE_LIMIT
}

/// A quick check on a serialized reply before parsing it: false only when no
/// text in it can be over either limit. JSON escapes each line ending in a
/// string as `\n`, and joining its text parts adds at most one line each.
pub fn json_text_may_exceed_limits(body: &[u8]) -> bool {
    body.len() > TEXT_LIMIT
        || memchr::memmem::find_iter(body, b"\\n").count()
            + memchr::memmem::find_iter(body, b"\"text\"").count()
            > LINE_LIMIT
}

fn newline_count(text: &str) -> usize {
    memchr::memchr_iter(b'\n', text.as_bytes()).count()
}

/// `1234567` as `1,234,567`, matching the trailer's spelled-out line limit.
fn grouped(number: usize) -> String {
    let digits = number.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}
/// Called after reminders and the status bar, so the host never cuts off recovery text.
pub fn cap(ctx: &AppContext, session: &str, tool: &str, response: &Response, text: &mut String) {
    cap_with_scope(&OutputScope::new(ctx, session, None), tool, response, text);
}

/// Cap rendered text using the caller's existing output-retention scope.
pub fn cap_with_scope(scope: &OutputScope, tool: &str, response: &Response, text: &mut String) {
    let footer = if response.data["task_id"].is_string() {
        crate::bash_background::conflict_hint::footer(text)
            .unwrap_or_default()
            .to_owned()
    } else {
        String::new()
    };
    text.truncate(text.len() - footer.len());
    cap_body_with_scope(scope, tool, response, text, &footer);
    text.push_str(&footer);
}

fn cap_body_with_scope(
    scope: &OutputScope,
    tool: &str,
    response: &Response,
    text: &mut String,
    footer: &str,
) {
    // Byte pages can contain literal lines that look like recovery trailers.
    // Treat those as captured output, not as list or URL metadata.
    let byte_page = response.data["output_page_text"].is_string()
        || response.data["stderr_page_text"].is_string();
    if text.len() <= TEXT_LIMIT {
        let trailing_envelope = if byte_page {
            None
        } else {
            native_envelope_line(&response.data, text)
        };
        if let Some((start, envelope)) = trailing_envelope
            .filter(|(start, envelope)| start + envelope.len() < text.trim_end_matches('\n').len())
        {
            text.replace_range(start..start + envelope.len(), "");
            text.truncate(text.trim_end_matches('\n').len());
            text.push('\n');
            text.push_str(&envelope);
        }
        // Moving the envelope leaves an empty line where it was, so check
        // both limits on the moved text.
        if text.len() + footer.len() <= TEXT_LIMIT
            && line_count(text) + newline_count(footer) <= LINE_LIMIT
        {
            return;
        }
    }
    if cap_read(response, text).is_some() {
        return;
    }
    let total = text.len();
    let existing = response.data.get("output_path").and_then(serde_json::Value::as_str)
        .map(PathBuf::from)
        .filter(|path| scope.bash.is_session_owned_artifact_path(&scope.session, path))
        // A task capture is reusable only if it contains the entire rendered reply,
        // not just stdout without stderr, formatting or appended reminders.
        .filter(|path| {
            std::fs::metadata(path).is_ok_and(|meta| meta.len() == total as u64)
                && scope.bash.read_artifact_path(&scope.session, path)
                    .is_some_and(|result| result.is_ok_and(|bytes| bytes == text.as_bytes()))
        });
    let path = existing
        .map(Ok)
        .unwrap_or_else(|| scope.files.save(scope, text))
        .map_err(|error| {
            log::error!(
                "could not save {tool} result for {}: {error}",
                scope.session
            );
            error.to_string()
        });
    let trailer_for = |limit: CutLimit| {
        let (saved, failed, total) = match limit {
            CutLimit::Bytes => (
                CUT_TRAILER,
                SAVE_FAILED_TRAILER,
                format!("{:.1}", total as f64 / 1024.0),
            ),
            CutLimit::Lines => (
                LINE_CUT_TRAILER,
                LINE_SAVE_FAILED_TRAILER,
                grouped(line_count(text)),
            ),
        };
        match &path {
            Ok(path) => saved
                .replace("<total>", &total)
                .replace(
                    "<hint>",
                    aft_base::tool_gate::reply_hint("read", "; read it with read and a line range"),
                )
                .replace("<path>", &path.display().to_string()),
            Err(error) => save_failed_trailer(failed, &total, error),
        }
    };
    // A list's pagination contract remains visible even if its rows exceed
    // the transport budget. Save the original text, including these lines.
    let text_only = response.data.is_null()
        || response
            .data
            .as_object()
            .is_some_and(|object| object.is_empty());
    let list_metadata = std::iter::once(&response.data)
        .chain(response.data.get("details"))
        .filter_map(serde_json::Value::as_object)
        .any(|object| object.keys().any(|key| key.ends_with("_list_envelope")));
    let envelope = if byte_page {
        String::new()
    } else {
        native_envelope_line(&response.data, text)
            .or_else(|| url_recovery_line(text))
            .map(|(_, line)| line)
            .unwrap_or_else(|| {
                if text_only || list_metadata {
                    text.lines()
                        .rfind(|line| envelope_parts(line).is_some())
                        .unwrap_or("")
                        .to_owned()
                } else {
                    String::new()
                }
            })
    };
    let envelope_bytes = if envelope.is_empty() {
        0
    } else {
        envelope.len() + 1
    };
    // Name the limit that cut first. Text within the byte limit was cut by
    // lines; text over both was cut by whichever limit keeps less of it.
    let byte_trailer = trailer_for(CutLimit::Bytes);
    let limit = if total + footer.len() <= TEXT_LIMIT {
        CutLimit::Lines
    } else {
        cut_end(text, &byte_trailer, &envelope, footer).1
    };
    let trailer = match limit {
        CutLimit::Bytes => byte_trailer,
        CutLimit::Lines => trailer_for(CutLimit::Lines),
    };
    if trailer.len() + envelope_bytes + 1 + footer.len() > TEXT_LIMIT {
        // Pathological batches can contain more trailers than fit in a reply.
        // They remain intact in the saved result rather than hiding recovery.
        render_cut_with_data(text, &trailer, "", footer, &response.data);
    } else {
        render_cut_with_data(text, &trailer, &envelope, footer, &response.data);
    }
}

/// Read already supplies a recovery footer. Reclaim whole source lines for its
/// marked tail and finalization notices instead of saving another copy of the file.
fn cap_read(response: &Response, text: &mut String) -> Option<()> {
    let data = std::iter::once(&response.data)
        .chain(response.data.get("details"))
        .find(|data| {
            data.get("read_output_tail")
                .is_some_and(|tail| tail.is_u64() || tail.is_null())
                || data["read_output_frozen"] == true
                || data
                    .get("hashline_tag")
                    .is_some_and(serde_json::Value::is_string)
        })?;
    let content = data.get("content")?.as_str()?;
    let start = text.find(content)?;
    let after_content = start + content.len();
    // Only the reply knows if the agent gave a range: take the footer that it has.
    let (ranged, paging) = [false, true]
        .map(|ranged| (ranged, crate::subc_format::format_read_footer(ranged, data)))
        .into_iter()
        .find(|(_, paging)| !paging.is_empty() && text[after_content..].starts_with(paging))
        .unwrap_or_default();
    let has_paging = !paging.is_empty();
    let after_paging = after_content + if has_paging { paging.len() } else { 0 };
    if data["read_output_frozen"] == true || data.get("hashline_tag").is_some() {
        // Hashline publishes exactly the rendered rows, and has already
        // recorded them as seen. Keep that rendering intact, spending its
        // reserved headroom on the most recent notices. The last line of the
        // reply may lack a line ending, so leave one line for it.
        let allowance = TEXT_LIMIT.checked_sub(after_paging)?;
        let newline_allowance =
            (LINE_LIMIT - 1).checked_sub(newline_count(&text[..after_paging]))?;
        let suffix = notice_suffix(&text[after_paging..], allowance, newline_allowance).to_owned();
        text.replace_range(after_paging.., &suffix);
        return Some(());
    }
    let body_end = match data
        .get("read_output_tail")
        .and_then(serde_json::Value::as_u64)
    {
        Some(tail) => usize::try_from(tail).ok()?,
        None => content.len(),
    };
    let body = content.get(..body_end)?;
    let native_tail = content.get(body_end..)?;
    let notices = &text[after_paging..];
    // Choose the kept source lines and the notice suffix so that the reply,
    // with `footer` after the native tail, fits both limits. Returns the
    // length of the kept notice suffix and the end of the kept source lines.
    let fit = |footer: &str| -> Option<(usize, usize)> {
        let remaining = TEXT_LIMIT.checked_sub(start + native_tail.len() + footer.len())?;
        // Leave one line for a last line without a line ending.
        let remaining_newlines = (LINE_LIMIT - 1).checked_sub(
            newline_count(&text[..start]) + newline_count(native_tail) + newline_count(footer),
        )?;
        let first_line_bytes = body.find('\n').map_or(0, |newline| newline + 1);
        // If notices alone exceed the budget, retain their whole-line suffix
        // (including the status bar) after the read recovery text.
        let appended = notice_suffix(
            notices,
            remaining.saturating_sub(first_line_bytes),
            remaining_newlines.saturating_sub(usize::from(first_line_bytes > 0)),
        );
        let allowance = remaining - appended.len();
        let byte_end = body.as_bytes()[..allowance.min(body.len())]
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |newline| newline + 1);
        let line_allowance = remaining_newlines - newline_count(appended);
        let line_end = match line_allowance.checked_sub(1) {
            Some(back) => memchr::memchr_iter(b'\n', body.as_bytes())
                .nth(back)
                .map_or(body.len(), |newline| newline + 1),
            None => 0,
        };
        Some((appended.len(), byte_end.min(line_end)))
    };
    let (mut appended, mut end) = fit(if has_paging { &paging } else { "" })?;
    // A read cut here must still say where to continue. A truncated read's
    // paging footer, its native size notice or its scan budget note already
    // does; otherwise add the paging footer, sized for the largest line
    // numbers it can name. A scan gap alone is not enough: a read that clipped
    // an overlong line but showed every requested row ends with the clipped
    // line notice instead of the scan budget note, which names no next row.
    let has_recovery = (has_paging && data["truncated"] == true)
        || native_tail.contains("... (output truncated at ")
        || native_tail.contains(&scan_note_prefix(&data["lines_read"]));
    let mut add_footer = false;
    if end < body.len() && !has_recovery {
        let lines_read = usize::try_from(data.get("lines_read")?.as_u64()?).ok()?;
        let reserve = read_cut_footer(data, lines_read.saturating_sub(1))?;
        (appended, end) = fit(&reserve)?;
        add_footer = true;
    }
    let appended = &notices[notices.len() - appended..];
    let kept = body[..end].lines().count();
    let mut visible_data = data.clone();
    visible_data["lines_read"] = kept.into();
    let first = data.get("start_line")?.as_u64()?;
    visible_data["end_line"] = (first + kept.saturating_sub(1) as u64).into();
    let mut tail = native_tail.to_string();
    if data
        .get("scan_gap")
        .is_some_and(serde_json::Value::is_string)
    {
        tail = tail.replacen(
            &scan_note_prefix(&data["lines_read"]),
            &scan_note_prefix(&kept.into()),
            1,
        );
    }
    if end < body.len() {
        // The clipped-line notice no longer covers every line in the range.
        tail = tail.replacen(
            &format!("\nAll lines in range shown ({}); l", data["lines_read"]),
            "\nL",
            1,
        );
    }
    // The second fit can drop a long notice and keep all rows again.
    if add_footer && end < body.len() {
        tail.push_str(&read_cut_footer(data, kept)?);
    } else if has_paging {
        tail.push_str(&crate::subc_format::format_read_footer(
            ranged,
            &visible_data,
        ));
    }
    tail.push_str(appended);
    text.replace_range(start + end.., &tail);
    Some(())
}

/// How a read's scan budget note begins when it reports `shown` rows; its
/// presence in the read's tail means the reply already names omitted rows.
fn scan_note_prefix(shown: &serde_json::Value) -> String {
    format!("\nshown {shown} of at least ")
}

/// The continuation line for a read cut here to its first `kept` lines, in the
/// read's own wording: its paging footer when the file's length is known, and
/// otherwise the note a ranged read ends with when its budget stops it.
fn read_cut_footer(data: &serde_json::Value, kept: usize) -> Option<String> {
    match data.get("total_lines").and_then(serde_json::Value::as_u64) {
        Some(_) => {
            let mut visible = data.clone();
            visible["truncated"] = true.into();
            visible["lines_read"] = kept.into();
            let first = data.get("start_line")?.as_u64()?;
            visible["end_line"] = (first + kept.saturating_sub(1) as u64).into();
            Some(crate::subc_format::format_read_footer(false, &visible))
        }
        None => {
            let examined = data.get("lines_read")?.as_u64()?;
            let scanned = data.get("scan_bytes_examined")?.as_u64()?;
            let note = crate::commands::read::scan_budget_note(
                kept,
                usize::try_from(examined).ok()?,
                usize::try_from(scanned).ok()?,
            );
            Some(format!("\n{}", note.trim_end_matches('\n')))
        }
    }
}

/// The whole-line end of `text` that fits `budget` bytes and holds at most
/// `newline_budget` line endings. It starts at a line ending, so it continues
/// the line before it.
fn notice_suffix(text: &str, budget: usize, newline_budget: usize) -> &str {
    let mut skip = 0;
    if text.len() > budget {
        let excess = text.len() - budget;
        skip = text.as_bytes()[excess..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(text.len(), |newline| excess + newline);
    }
    if newline_count(text) > newline_budget {
        let line_skip = match newline_budget.checked_sub(1) {
            Some(back) => memchr::memrchr_iter(b'\n', text.as_bytes())
                .nth(back)
                .unwrap_or(0),
            None => text.len(),
        };
        skip = skip.max(line_skip);
    }
    &text[skip..]
}

fn save_failed_trailer(template: &str, total: &str, reason: &str) -> String {
    // An error may contain an oversized path. Reserve almost all of the budget
    // for useful tool text, and keep the recovery notice on one line.
    let reason = reason.replace(['\r', '\n'], " ");
    let end = reason.floor_char_boundary(reason.len().min(1024));
    let end =
        aft_base::text_boundary::preserve_token_boundaries(reason.as_bytes(), 0..end, 1024).end;
    template
        .replace("<total>", total)
        .replace("<reason>", &reason[..end])
}

/// The limit that decided where a cut result ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CutLimit {
    Bytes,
    Lines,
}

/// Where the kept start of `text` ends so that it and the ending lines fit
/// both limits, and which limit set that end.
fn cut_end(text: &str, trailer: &str, envelope: &str, footer: &str) -> (usize, CutLimit) {
    let envelope_bytes = if envelope.is_empty() {
        0
    } else {
        envelope.len() + 1
    };
    let capacity = TEXT_LIMIT.saturating_sub(trailer.len() + envelope_bytes + 1 + footer.len());
    let mut end = capacity.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    if let Some(newline) = text[..end].rfind('\n') {
        if newline >= end * 3 / 4 {
            end = newline;
        }
    }
    // The trailer, optional envelope and footer all count toward the line limit.
    let kept_lines = LINE_LIMIT - 1 - usize::from(!envelope.is_empty()) - newline_count(footer);
    match memchr::memchr_iter(b'\n', text.as_bytes()).nth(kept_lines - 1) {
        Some(newline) if newline < end => (newline, CutLimit::Lines),
        _ => (
            aft_base::text_boundary::preserve_token_boundaries(text.as_bytes(), 0..end, capacity)
                .end,
            CutLimit::Bytes,
        ),
    }
}

#[cfg(test)]
#[test]
fn token_boundaries_protect_the_final_reply_and_structured_fields() {
    let token = "Az-012345_6789+/=BCDef";
    let trailer = "[output cut]";
    let prefix = " ".repeat(TEXT_LIMIT - trailer.len() - 1 - 10);
    let text = format!("{prefix}{token} rest");
    assert_eq!(cut_end(&text, trailer, "", "").0, prefix.len());

    let mut row = serde_json::json!({});
    bounded_record_field(
        &mut row,
        "snippet",
        "snippet",
        &format!("{} {token}", "a".repeat(64)),
        78,
    );
    assert_eq!(row["snippet"], format!("{} …", "a".repeat(64)));
    assert_eq!(row["snippet_truncated"], true);
}

#[cfg(test)]
fn render_cut(text: &mut String, trailer: &str, envelope: &str) {
    render_cut_with_data(text, trailer, envelope, "", &serde_json::Value::Null);
}

fn render_cut_with_data(
    text: &mut String,
    trailer: &str,
    envelope: &str,
    footer: &str,
    data: &serde_json::Value,
) {
    let end = cut_end(text, trailer, envelope, footer).0;
    let corrected = envelope_parts(envelope)
        .map(|(shown, tail)| {
            let start = text.rfind(envelope).expect("rendered envelope");
            let visible = if start <= end {
                shown
            } else {
                visible_list_rows(data, text, &text[..end], tail).min(shown)
            };
            (start, format!("shown {visible} of {tail}"))
        })
        .or_else(|| {
            let (_, tail) = url_recovery_parts(envelope)?;
            let start = text.rfind(envelope)?;
            // The finalizer can cut again after appending a status bar. Keep the
            // URL's narrowing advice, but report only the source bytes still shown.
            Some((start, format!("truncated at {end} of {tail}")))
        });
    text.truncate(end);
    if let Some((start, _)) = &corrected {
        if *start < text.len() {
            let finish = (*start + envelope.len()).min(text.len());
            text.replace_range(*start..finish, "");
        }
    }
    text.truncate(text.trim_end_matches('\n').len());
    text.push('\n');
    text.push_str(trailer);
    if let Some((_, envelope)) = corrected {
        text.push('\n');
        text.push_str(&envelope);
    }
}

fn envelope_parts(line: &str) -> Option<(usize, &str)> {
    let (shown, tail) = line.strip_prefix("shown ")?.split_once(" of ")?;
    tail.contains(" (").then_some(())?;
    Some((shown.parse().ok()?, tail))
}

fn url_recovery_parts(line: &str) -> Option<(usize, &str)> {
    let (shown, tail) = line.strip_prefix("truncated at ")?.split_once(" of ")?;
    let (total, narrow) = tail.split_once(" bytes; narrow with ")?;
    let shown = shown.parse::<usize>().ok()?;
    (shown < total.parse::<usize>().ok()? && !narrow.is_empty()).then_some((shown, tail))
}

fn url_recovery_line(text: &str) -> Option<(usize, String)> {
    text.rmatch_indices("\ntruncated at ")
        .find_map(|(start, _)| {
            let start = start + 1;
            let line = text[start..].lines().next()?;
            url_recovery_parts(line)?;
            Some((start, line.to_owned()))
        })
}

fn native_envelope_line(data: &serde_json::Value, text: &str) -> Option<(usize, String)> {
    std::iter::once(data)
        .chain(data.get("details"))
        .filter_map(serde_json::Value::as_object)
        .flat_map(|object| object.iter())
        .filter(|(key, _)| key.ends_with("_list_envelope"))
        .filter_map(|(_, value)| {
            if value.get("reason").is_none_or(serde_json::Value::is_null) {
                return None;
            }
            let envelope =
                serde_json::from_value::<crate::list_envelope::ListEnvelope>(value.clone()).ok()?;
            let line = crate::list_surfaces::render_envelope_trailer(&envelope)?;
            let start = text
                .match_indices(line.as_str())
                .filter(|(start, _)| {
                    (*start == 0 || text.as_bytes()[*start - 1] == b'\n')
                        && text
                            .as_bytes()
                            .get(*start + line.len())
                            .is_none_or(|byte| *byte == b'\n')
                })
                .map(|(start, _)| start)
                .last()?;
            Some((start, line))
        })
        .max_by_key(|(start, _)| *start)
}

fn visible_list_rows(data: &serde_json::Value, full: &str, visible: &str, tail: &str) -> usize {
    let unit = tail
        .split(" (")
        .next()
        .unwrap_or("")
        .split_whitespace()
        .last()
        .unwrap_or("");
    if unit == "results"
        && data
            .get("matches")
            .and_then(serde_json::Value::as_array)
            .is_some()
    {
        // AST entries are rendered by this same helper. Walking complete row
        // strings avoids mistaking a captured source line for the next match.
        let mut cursor = 0;
        return data["matches"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| {
                let rendered = crate::subc_format::format_ast_search_match(row);
                let Some(offset) = full[cursor..].find(&rendered) else {
                    return false;
                };
                let start = cursor + offset;
                cursor = start + rendered.len();
                start + rendered.find('\n').unwrap_or(rendered.len()) <= visible.len()
            })
            .count();
    }
    if unit == "lines"
        && data
            .get("bash_output_list_envelope")
            .is_some_and(serde_json::Value::is_object)
    {
        let output = data
            .get("output_preview")
            .or_else(|| data.get("output"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .trim_end_matches('\n');
        if !output.is_empty() {
            if let Some(start) = full.find(output) {
                let end = visible.len().saturating_sub(start).min(output.len());
                return crate::list_surfaces::bash::count_output_lines(
                    &output[..output.floor_char_boundary(end)],
                );
            }
        }
        return 0;
    }
    let numbered_row = |line: &str| {
        line.trim_start()
            .split_once(": ")
            .is_some_and(|(number, _)| {
                !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
            })
    };
    if matches!(unit, "rows" | "lines") && full.lines().any(numbered_row) {
        return visible.lines().filter(|line| numbered_row(line)).count();
    }
    if unit == "results" {
        return crate::subc_format::visible_search_result_count(data, full, visible);
    }
    if unit == "files" {
        return crate::subc_format::visible_file_row_count(data, full, visible);
    }
    let infer_from_text =
        data.is_null() || data.as_object().is_some_and(|object| object.is_empty());
    let tree_rows = data
        .get("tree_list_envelope")
        .is_some_and(serde_json::Value::is_object)
        || (infer_from_text
            && unit == "items"
            && full
                .lines()
                .filter_map(|line| line.strip_prefix("  ↳ "))
                .any(|line| line.contains(" [") || line.starts_with("+ ")));
    if tree_rows {
        return visible
            .lines()
            .filter_map(|line| line.strip_prefix("  ↳ "))
            .map(|line| {
                line.strip_prefix("+ ")
                    .and_then(|line| line.split_once(" unresolved external call"))
                    .and_then(|(count, _)| count.parse::<usize>().ok())
                    .unwrap_or(1)
            })
            .sum();
    }
    if unit == "items"
        && (data
            .get("callers_list_envelope")
            .is_some_and(serde_json::Value::is_object)
            || (infer_from_text && full.lines().any(|line| line.starts_with("  ↳ "))))
    {
        return visible
            .lines()
            .filter_map(|line| line.strip_prefix("  ↳ "))
            .map(|line| {
                line.split(':')
                    .find(|part| part.starts_with(|ch: char| ch.is_ascii_digit()))
                    .map(|part| {
                        part.chars()
                            .take_while(|ch| ch.is_ascii_digit() || matches!(ch, ',' | ' '))
                            .collect::<String>()
                    })
                    .map_or(0, |numbers| {
                        numbers
                            .split(',')
                            .filter(|number| number.trim().parse::<u64>().is_ok())
                            .count()
                    })
            })
            .sum();
    }
    if unit == "sites" {
        return visible
            .lines()
            .filter(|line| {
                !line.starts_with(' ')
                    && line
                        .rsplit_once(':')
                        .is_some_and(|(_, number)| number.parse::<u64>().is_ok())
            })
            .count();
    }
    if unit == "paths" {
        return visible
            .lines()
            .filter(|line| {
                line.strip_prefix("Path ")
                    .is_some_and(|number| number.parse::<usize>().is_ok())
            })
            .count();
    }
    if unit == "hops" {
        return visible
            .lines()
            .filter(|line| line.contains(" [") && line.contains(']'))
            .count();
    }
    if unit == "items"
        && (data
            .get("details")
            .is_some_and(serde_json::Value::is_object)
            || (infer_from_text
                && full.lines().any(|line| {
                    line.starts_with("Dead code:") || line.starts_with("diagnostics details")
                })))
    {
        return visible_inspect_rows(full, visible, tail);
    }
    // Text-only row lists carry one entry per non-empty line. Metadata and
    // their envelope are not entries in that list.
    visible
        .lines()
        .filter(|line| {
            !line.trim().is_empty()
                && envelope_parts(line).is_none()
                && !line.starts_with("[output ")
                && !line.starts_with("Found ")
        })
        .count()
}

fn visible_inspect_rows(full: &str, visible: &str, tail: &str) -> usize {
    let footer = format!(" of {tail}");
    let end = full.rfind(&footer).unwrap_or(full.len());
    let mut section = "";
    let mut start = 0;
    let mut offset = 0;
    let mut indent = 2;
    for line in full[..end].split_inclusive('\n') {
        let main = [
            "Dead code:",
            "Unused exports:",
            "Duplicates:",
            "Cyclomatic complexity:",
            "Import cycles:",
            "TODOs:",
            "diagnostics details",
            "Affected files:",
        ]
        .iter()
        .find(|heading| line.starts_with(**heading))
        .copied();
        if let Some(main) = main {
            section = main;
            start = offset + line.len();
            indent = 2;
        }
        if line.starts_with("  generated:") || line.starts_with("  test-only usage:") {
            start = offset + line.len();
            indent = 4;
        }
        offset += line.len();
    }
    if start >= visible.len() {
        return 0;
    }
    visible[start..]
        .lines()
        .filter(|line| {
            if section == "diagnostics details" {
                return line.starts_with("- ");
            }
            if line.starts_with("shown ") {
                return false;
            }
            let spaces = line.bytes().take_while(|byte| *byte == b' ').count();
            if spaces != indent {
                return false;
            }
            match section {
                "Dead code:" | "Unused exports:" => line.contains("::"),
                "Duplicates:" => line.contains(" == "),
                "Cyclomatic complexity:" | "TODOs:" => line.contains(':'),
                "Import cycles:" => line.contains(" ["),
                "Affected files:" => !line.trim().is_empty(),
                _ => false,
            }
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use aft_engine::test_bridge::search_misc::output::OutputFilesTest as _;
    use serde_json::{json, Value};

    #[test]
    fn reply_availability_omits_the_saved_result_read_hint_but_keeps_the_file() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = context(temp.path(), &temp.path().join("store"));
        let response = Response::success("cap", json!({"text": "result"}));
        let original = "a line of output\n".repeat(3_000);
        for (off, suffix) in [
            (vec![], "; read it with read and a line range]"),
            (vec!["read".into()], "]"),
        ] {
            let _scope = aft_base::tool_gate::ReplyToolAvailability::configured(off).enter();
            let mut text = original.clone();
            cap(&ctx, "owner", "grep", &response, &mut text);
            let (_, path) = text.rsplit_once("; full result saved to ").unwrap();
            let path = path.strip_suffix(suffix).unwrap();
            assert_eq!(std::fs::read_to_string(path).unwrap(), original);
        }
    }

    fn context(root: &Path, storage: &Path) -> AppContext {
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.to_path_buf()),
                storage_dir: Some(storage.to_path_buf()),
                file_access: aft_base::config::FileAccessConfig {
                    outside_project: aft_base::config::OutsideProject::Refuse,
                },
                ..Default::default()
            },
        )
        .with_test_checkpoint_store();
        ctx.set_harness(crate::harness::Harness::Opencode);
        ctx
    }

    fn saved_path(text: &str) -> PathBuf {
        PathBuf::from(
            text.rsplit_once("; full result saved to ")
                .unwrap()
                .1
                .split_once("; read it with read and a line range]")
                .unwrap()
                .0,
        )
    }

    fn check(tool: &str, data: Value) {
        let temp = tempfile::tempdir().unwrap();
        let ctx = context(temp.path(), &temp.path().join("store"));
        let response = Response::success("cap", data.clone());
        let format =
            crate::subc_format::FormatContext::from_tool_call(tool, &json!({}), temp.path());
        let original = crate::subc_format::format_response_with_context(tool, &response, &format);
        eprintln!(
            "uncut backstop fixture: tool={tool} bytes={}",
            original.len()
        );
        assert!(
            original.len() > TEXT_LIMIT,
            "fixture did not exceed budget for {tool}"
        );
        let mut text = original.clone();
        cap(&ctx, "owner", tool, &response, &mut text);
        let path = saved_path(&text);
        assert!(path.is_absolute());
        // Compare resolved forms: on Windows the saved path and the storage
        // folder can differ in spelling (8.3 short names, the \\?\ prefix)
        // while naming the same folder.
        let results_dir = std::fs::canonicalize(ctx.harness_dir().join("tool-results")).unwrap();
        assert!(
            std::fs::canonicalize(&path)
                .unwrap()
                .starts_with(&results_dir),
            "{tool}: {} is not under {}",
            path.display(),
            results_dir.display()
        );
        assert!(text.len() <= 51_200, "{tool}: {}", text.len());
        assert!(
            line_count(&text) <= 2_000,
            "{tool}: {} lines",
            line_count(&text)
        );
        // Fixtures of many short rows reach the line limit first.
        let byte_trailer = format!("[output cut at 50 KB of {:.1} KB; full result saved to {}; read it with read and a line range]", original.len() as f64 / 1024.0, path.display());
        let line_trailer = format!("[output cut at 2,000 lines of {} lines; full result saved to {}; read it with read and a line range]", grouped(line_count(&original)), path.display());
        assert!(
            text.ends_with(&byte_trailer) || text.ends_with(&line_trailer),
            "{tool}: incorrect trailer"
        );
        assert_eq!(std::fs::read(&path).unwrap(), original.as_bytes());
        assert_eq!(response.data, data, "structured content must remain uncut");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(path.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
    }

    #[test]
    fn status_byte_page_keeps_envelope_like_stdout_in_place() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = context(temp.path(), &temp.path().join("store"));
        let original = "Task bash-0000000000000001: completed (exit 0)\n\
                        output page (next outputOffset: 55, has_more: false):\n\
                        shown 3 of 10 lines (cap)\n\
                        last line\n";
        let response = Response::success(
            "page",
            json!({
                "bash_output_list_envelope": crate::list_surfaces::bash::build_bash_output_envelope(3, 10).unwrap(),
                "output_page_text": "shown 3 of 10 lines (cap)\nlast line\n",
                "output_next_offset": 55,
                "output_has_more": false,
            }),
        );
        let mut text = original.to_owned();
        cap(&ctx, "owner", "bash_status", &response, &mut text);
        assert_eq!(text, original, "stdout is not a list trailer");

        let mut text = format!("{original}{}", "appended status row\n".repeat(LINE_LIMIT));
        cap(&ctx, "owner", "bash_status", &response, &mut text);
        assert!(text.starts_with(original));
        assert!(text.contains("[output cut"));
        assert_eq!(text.matches("shown 3 of 10 lines (cap)").count(), 1);
    }

    #[test]
    fn status_bar_recapping_preserves_url_narrowing_and_visible_byte_count() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = context(temp.path(), &temp.path().join("store"));
        ctx.update_status_bar_todos(Some(7));
        let source = "界".repeat(17_048);
        let original = format!(
            "{source}\ntruncated at {} of 90000 bytes; narrow with symbols",
            source.len()
        );
        assert!(original.len() <= TEXT_LIMIT);
        assert!(original.len() + "\n\n[AFT E? W? | T7]".len() > TEXT_LIMIT);
        let mut response = Response::success("url", json!({"text": original, "complete": false}));
        crate::response_finalize::finalize_response_with_bg_completions(
            &mut response,
            &ctx,
            "url-session",
            "outline",
            false,
        );
        let text = response.data["text"].as_str().unwrap();
        assert!(text.len() <= TEXT_LIMIT);
        let (visible, _) = text.split_once("\n[output cut").expect("final cap ran");
        assert!(
            text.ends_with(&format!(
                "truncated at {} of 90000 bytes; narrow with symbols",
                visible.len()
            )),
            "{text:?}"
        );
        assert_eq!(response.data["complete"], false);
        let saved = std::fs::read_to_string(saved_path(text)).unwrap();
        assert!(saved.ends_with("\n\n[AFT E? W? | T7]"));
        assert!(saved.contains("of 90000 bytes; narrow with symbols"));
    }

    #[test]
    fn tool_output_cap_zoom_batch() {
        let symbols: Vec<_> = (0..300)
            .map(|i| {
                json!({
                    "name": format!("symbol_{i}"),
                    "response": {"success":true, "name":format!("symbol_{i}"), "kind":"function",
                        "range":{"start_line":1,"end_line":10}, "content":"line();\n".repeat(100)}
                })
            })
            .collect();
        check("zoom", json!({"symbols":symbols}));
    }

    #[test]
    fn tool_output_cap_outline() {
        check(
            "outline",
            json!({"text":"  function outline_symbol() 1:20\n".repeat(6000)}),
        );
    }

    #[test]
    fn tool_output_cap_conflicts() {
        check(
            "conflicts",
            json!({"text":"1: <<<<<<< HEAD\n2: ours\n3: =======\n4: theirs\n5: >>>>>>> branch\n".repeat(3000)}),
        );
    }

    #[test]
    fn tool_output_cap_ast_search() {
        let matches: Vec<_> = (0..4000).map(|i| json!({"file":"src/main.ts", "line":i+1, "text":"console.log(long_variable_name);"})).collect();
        check(
            "ast_search",
            json!({"matches":matches, "total_matches":4000,"files_with_matches":1,"files_searched":1,"complete":true}),
        );
    }

    #[test]
    fn tool_output_cap_bash_status() {
        check(
            "bash_status",
            json!({"task_id":"bash-0123456789abcdef", "mode":"pipes", "status":"completed", "exit_code":0, "output_preview":"status output\n".repeat(12000)}),
        );
    }

    #[test]
    fn tool_output_cap_bash_and_watch_two_megabyte_line() {
        let output = "x".repeat(2 * 1024 * 1024);
        check(
            "bash",
            json!({"output":format!("Task bash-0123456789abcdef: completed\n{output}")}),
        );
        check(
            "bash_watch",
            json!({"output":format!("Task bash-0123456789abcdef: completed\nWaited 1ms; task exited.\n{output}"), "output_preview":output}),
        );
    }

    #[test]
    fn bash_conflict_hint_survives_reply_caps() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = context(temp.path(), &temp.path().join("store"));
        let response = Response::success("id", json!({"task_id":"bash-0123456789abcdef"}));
        for mut text in ["x".repeat(TEXT_LIMIT), "output\n".repeat(LINE_LIMIT)] {
            crate::bash_background::conflict_hint::append(&mut text, "conflicts");
            cap(&ctx, "owner", "bash", &response, &mut text);
            assert!(!exceeds_limits(&text));
            assert!(text.ends_with(
                "[Hint] Use conflicts to see all conflict regions across files in a single call."
            ));
            assert_eq!(text.matches("[Hint]").count(), 1);
        }
    }

    #[test]
    fn tool_output_cap_small_results_are_byte_identical() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = context(temp.path(), &temp.path().join("store"));
        for original in ["", "already formatted\n", &"界".repeat(17066)] {
            let mut text = original.to_owned();
            cap(
                &ctx,
                "owner",
                "zoom",
                &Response::success("id", json!({})),
                &mut text,
            );
            assert_eq!(text, original);
        }
        assert!(ctx.output_files().files_are_empty());
    }

    #[test]
    fn tool_output_cap_utf8_and_line_boundaries_and_list_envelope() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = context(temp.path(), &temp.path().join("store"));
        let response = Response::success("id", json!({}));
        for original in ["🦀界".repeat(20000), "a complete line 🦀\n".repeat(10000)] {
            let mut text = original.clone();
            cap(&ctx, "owner", "zoom", &response, &mut text);
            let prefix = text.split_once("\n[output cut").unwrap().0;
            assert!(original.starts_with(prefix));
            assert!(!prefix.contains('\u{fffd}'));
            if original.contains('\n') {
                assert!(prefix.ends_with("🦀"));
            } else {
                assert!(text.len() >= TEXT_LIMIT - 6);
            }
        }
        // Rows long enough that the byte limit, not the line limit, cuts.
        let row = "row".repeat(15);
        let envelope = "shown 20000 of 30000 rows (cap) · narrow: symbols";
        let mut text = format!("{}\n{envelope}", format!("{row}\n").repeat(20000));
        cap(&ctx, "owner", "zoom", &response, &mut text);
        let rows = text.lines().filter(|line| *line == row).count();
        assert!(rows > 0 && rows < 20000);
        assert_eq!(
            text.lines().last().unwrap(),
            format!("shown {rows} of 30000 rows (cap) · narrow: symbols")
        );
        assert!(text
            .lines()
            .nth_back(1)
            .unwrap()
            .starts_with("[output cut at 50 KB of "));
        assert!(text.len() <= TEXT_LIMIT);
    }

    #[test]
    fn tool_output_cap_recounts_ast_and_grep_headers_and_keeps_envelope_last() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = context(temp.path(), &temp.path().join("store"));
        for tool in ["ast_search", "grep"] {
            let matches: Vec<_> = (1..=2000).map(|line| json!({
                "file":"src/main.rs", "line":line, "text":"call(); ".repeat(30), "line_text":"call(); ".repeat(30),
            })).collect();
            let unit = if tool == "grep" {
                crate::list_envelope::Unit::Rows
            } else {
                crate::list_envelope::Unit::Results
            };
            let envelope = crate::list_envelope::ListEnvelope::new(
                2000,
                crate::list_envelope::Total::Exact(3000),
                unit,
                vec![crate::list_envelope::Reason::Budget],
                &["path"],
            );
            let mut data = json!({"matches":matches,"total_matches":3000,"files_searched":1,"files_with_matches":1,
                "matches_list_envelope":envelope});
            if tool == "grep" {
                data["text"] = json!(format!(
                    "src/main.rs\n{}",
                    (1..=2000)
                        .map(|line| format!("{line}: {}\n", "call(); ".repeat(30)))
                        .collect::<String>()
                ));
            }
            let response = Response::success("id", data.clone());
            let original = crate::subc_format::format_response(tool, &response, false);
            let mut text = original.clone();
            cap(&ctx, "owner", tool, &response, &mut text);
            let body = text.split_once("\n[output cut at ").unwrap().0;
            let shown = body
                .lines()
                .filter(|line| {
                    if tool == "grep" {
                        line.split_once(": ")
                            .is_some_and(|(number, _)| number.parse::<u64>().is_ok())
                    } else {
                        line.starts_with("src/main.rs:")
                    }
                })
                .count();
            assert!(shown > 0 && shown < 2000);
            assert_eq!(
                text.lines().last().unwrap(),
                format!("shown {shown} of 3000 {unit} (budget) · narrow: path")
            );
            assert_eq!(
                text.lines()
                    .filter(|line| line.starts_with("shown "))
                    .count(),
                1
            );
            assert_eq!(response.data, data, "structured content stays intact");
            assert_eq!(
                std::fs::read_to_string(saved_path(&text)).unwrap(),
                original
            );
            assert!(text.len() <= TEXT_LIMIT);
        }
    }

    #[test]
    fn tool_output_cap_keeps_native_list_envelope_after_finalization_notices_without_cutting() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = context(temp.path(), &temp.path().join("store"));
        let envelope = crate::list_envelope::ListEnvelope::new(
            2,
            crate::list_envelope::Total::Exact(3),
            crate::list_envelope::Unit::Rows,
            vec![crate::list_envelope::Reason::Cap],
            &["path"],
        );
        let line = crate::list_envelope::render_trailer(&envelope).unwrap();
        let response = Response::success("id", json!({"matches_list_envelope":envelope}));
        let mut text = format!("1: first\n2: second\n{line}\ncompletion reminder\nstatus bar");
        cap(&ctx, "owner", "grep", &response, &mut text);
        assert!(text.ends_with(&line));
        assert!(text.contains("completion reminder\nstatus bar"));
        assert_eq!(
            text.lines().filter(|row| row.starts_with("shown ")).count(),
            1
        );
        assert!(!text.contains("[output cut"));
        assert!(ctx.output_files().files_are_empty());
    }

    #[test]
    fn tool_output_cap_read_names_the_end_of_the_file_only_when_it_is_shown() {
        // The range of 300 lines is below the size at which a whole read names its end.
        for (ranged, lines) in [(false, 900), (true, 900), (true, 300)] {
            let temp = tempfile::tempdir().unwrap();
            let ctx = context(temp.path(), &temp.path().join("store"));
            let path = temp.path().join("complete.txt");
            let source: String = (1..=lines)
                .map(|line| format!("line-{line}-{}\n", "x".repeat(30)))
                .collect();
            std::fs::write(&path, source).unwrap();
            let mut params = json!({"file":path});
            if ranged {
                params["start_line"] = 1.into();
                params["end_line"] = lines.into();
            }
            let request = crate::protocol::RawRequest {
                id: "read-end".into(),
                command: "read".into(),
                lsp_hints: None,
                session_id: Some("owner".into()),
                params,
            };
            let response = crate::commands::read::handle_read(&request, &ctx);
            assert_eq!(response.data["truncated"], false, "{response:?}");
            let native = crate::subc_format::format_response("read", &response, ranged);
            let end = format!("\n(End of file - total {lines} lines)");
            assert!(native.ends_with(&end), "{native}");

            let mut short = format!("{native}\nstatus bar");
            cap(&ctx, "owner", "read", &response, &mut short);
            assert!(short.ends_with(&format!("{end}\nstatus bar")), "{short}");

            let reminder = format!("{}\n", "long completion reminder ".repeat(8));
            let count = (TEXT_LIMIT - native.len() / 2) / reminder.len();
            let notices = format!("\n{}status bar", reminder.repeat(count));
            let mut cut = format!("{native}{notices}");
            assert!(cut.len() > TEXT_LIMIT);
            cap(&ctx, "owner", "read", &response, &mut cut);
            assert!(cut.len() <= TEXT_LIMIT && cut.ends_with(&notices));
            assert!(!cut.contains(&format!("line-{lines}-")), "{cut}");
            assert!(!cut.contains("End of file"), "rows were cut: {cut}");
            assert!(cut.contains("\n(Showing lines 1-"), "{cut}");
        }
    }

    #[test]
    fn tool_output_cap_read_keeps_the_end_note_when_only_a_notice_is_cut() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = context(temp.path(), &temp.path().join("store"));
        let path = temp.path().join("two.txt");
        std::fs::write(&path, "a\nb\n").unwrap();
        let request = crate::protocol::RawRequest {
            id: "read-end".into(),
            command: "read".into(),
            lsp_hints: None,
            session_id: Some("owner".into()),
            params: json!({"file":path, "start_line":1, "end_line":2}),
        };
        let response = crate::commands::read::handle_read(&request, &ctx);
        let native = crate::subc_format::format_response("read", &response, true);
        let end = "\n(End of file - total 2 lines)";
        assert!(native.ends_with(end), "{native}");

        // One byte too many: the first fit drops the last row, the second the notice.
        let notice = "n".repeat(TEXT_LIMIT + 1 - native.len() - "\n\nstatus".len());
        let mut text = format!("{native}\n{notice}\nstatus");
        assert_eq!(text.len(), TEXT_LIMIT + 1);
        cap(&ctx, "owner", "read", &response, &mut text);
        assert!(text.starts_with(&native), "{text}");
        assert!(text.ends_with("status") && text.len() < 200, "{text}");
    }

    #[test]
    fn tool_output_cap_read_keeps_native_footer_with_long_reminders_and_status() {
        for (ranged, artifact) in [(false, false), (true, false), (true, true)] {
            let temp = tempfile::tempdir().unwrap();
            let ctx = context(temp.path(), &temp.path().join("store"));
            let source: String = (1..=2000)
                .map(|line| format!("line-{line}-{}\n", "界".repeat(27)))
                .collect();
            let path = if artifact {
                let scope = OutputScope::new(&ctx, "owner", None);
                scope.files.save(&scope, &source).unwrap()
            } else {
                let path = temp.path().join("huge.txt");
                std::fs::write(&path, &source).unwrap();
                path
            };
            let files_before = ctx.output_files().file_count();
            let mut params = json!({"file":path});
            if ranged {
                params["start_line"] = 31.into();
                params["end_line"] = 2000.into();
            }
            let request = crate::protocol::RawRequest {
                id: "read-cap".into(),
                command: "read".into(),
                lsp_hints: None,
                session_id: Some("owner".into()),
                params,
            };
            let response = crate::commands::read::handle_read(&request, &ctx);
            assert!(response.success, "{response:?}");
            let original_data = response.data.clone();
            let mut text = crate::subc_format::format_response("read", &response, ranged);
            let notices = format!(
                "\n<system-reminder>\n{}</system-reminder>\nstatus bar",
                "long completion reminder\n".repeat(800)
            );
            text.push_str(&notices);
            assert!(text.len() > TEXT_LIMIT);
            cap(&ctx, "owner", "read", &response, &mut text);

            assert!(text.len() <= TEXT_LIMIT, "{} bytes", text.len());
            assert!(text.ends_with(&notices));
            assert!(!text.contains("[output cut"));
            assert_eq!(ctx.output_files().file_count(), files_before);
            assert_eq!(response.data, original_data);

            let rows: Vec<_> = text
                .lines()
                .take_while(|line| line.trim_start().starts_with(|c: char| c.is_ascii_digit()))
                .collect();
            assert!(!rows.is_empty());
            let first = if ranged { 31 } else { 1 };
            for (index, row) in rows.iter().enumerate() {
                let (number, content) = row.trim_start().split_once(": ").unwrap();
                let number: usize = number.parse().unwrap();
                assert_eq!(number, first + index);
                assert_eq!(content, source.lines().nth(number - 1).unwrap());
            }
            let last = first + rows.len() - 1;
            assert!(last < response.data["end_line"].as_u64().unwrap() as usize);
            let last_row = *rows.last().unwrap();
            let tail = &text[text.find(last_row).unwrap() + last_row.len() + 1..];
            if artifact || !ranged {
                assert!(tail.starts_with(
                    "... (output truncated at 50KB, use startLine/endLine to read sections)\n"
                ));
            }
            if ranged && !artifact {
                assert!(tail.starts_with(&format!("\nshown {} of at least ", rows.len())));
                assert!(
                    tail.contains("(line or response scan budget) · narrow: startLine/endLine;")
                );
            }
            if !ranged {
                assert!(tail.contains(&format!(
                    "\n(Showing lines 1-{last} of 2000. Use startLine/endLine or offset/limit to read other sections.)"
                )));
            }

            let next = crate::protocol::RawRequest {
                params: json!({"file":path, "start_line":last + 1,"end_line":last + 1}),
                ..request
            };
            let next_response = crate::commands::read::handle_read(&next, &ctx);
            assert!(next_response.success, "{next_response:?}");
            assert_eq!(
                next_response.data["content"],
                format!("{}: {}\n", last + 1, source.lines().nth(last).unwrap())
            );
        }
    }

    #[test]
    fn tool_output_cap_read_keeps_recovery_when_notices_alone_exceed_limit() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = context(temp.path(), &temp.path().join("store"));
        let response = Response::success(
            "id",
            json!({
                "content":"1: first\n... (output truncated at 50KB, use startLine/endLine to read sections)\n",
                "read_output_tail":9,"lines_read":1,"start_line":1,"end_line":1,
                "total_lines":2000,"truncated":true
            }),
        );
        for notices in ["界".repeat(TEXT_LIMIT), "界\n".repeat(TEXT_LIMIT)] {
            let mut text = crate::subc_format::format_response("read", &response, false);
            text.push_str(&notices);
            text.push_str("\nstatus bar");
            cap(&ctx, "owner", "read", &response, &mut text);
            assert!(text.len() <= TEXT_LIMIT);
            assert!(text.starts_with(
                "1: first\n... (output truncated at 50KB, use startLine/endLine to read sections)\n"
            ));
            assert!(text.contains("Use startLine/endLine or offset/limit to read other sections."));
            assert!(text.ends_with("\nstatus bar"));
            assert!(!text.contains("[output cut"));
            assert!(ctx.output_files().files_are_empty());
        }
    }

    #[test]
    fn tool_output_cap_hashline_read_preserves_footer_and_exact_seen_lines_with_long_reminders() {
        for ranged in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(temp.path()).unwrap();
            let ctx = context(&root, &root.join("store"));
            assert!(
                ctx.hashline_bindings()
                    .register(
                        &root,
                        "owner",
                        crate::hashline::integration::RegistrationRequest {
                            configured_enabled: true,
                            edit_slot_survives: true,
                            read_slot_survives: true,
                        }
                    )
                    .effective
            );
            let source: String = (1..=2000)
                .map(|line| {
                    format!(
                        "line-{line}-{}\n",
                        if line % 5 == 0 {
                            "y".into()
                        } else {
                            "界".repeat(27)
                        }
                    )
                })
                .collect();
            let path = root.join("huge-hashline.txt");
            std::fs::write(&path, &source).unwrap();
            let mut params = json!({"file":path, "_hashline_requested_path":"huge-hashline.txt"});
            if ranged {
                params["start_line"] = 1.into();
                params["end_line"] = 2000.into();
            }
            let response = crate::commands::read::handle_read(
                &crate::protocol::RawRequest {
                    id: "read-hashline-cap".into(),
                    command: "read".into(),
                    lsp_hints: None,
                    session_id: Some("owner".into()),
                    params,
                },
                &ctx,
            );
            assert!(response.success, "{response:?}");
            assert_eq!(response.data["read_output_frozen"], true);
            let content = response.data["content"].as_str().unwrap();
            let mut text = crate::subc_format::format_response("read", &response, ranged);
            text.push_str(&format!(
                "\n<system-reminder>\n{}</system-reminder>\nstatus bar",
                "long reminder\n".repeat(1600)
            ));
            assert!(text.len() > TEXT_LIMIT);
            cap(&ctx, "owner", "read", &response, &mut text);
            assert!(text.len() <= TEXT_LIMIT);
            assert!(
                text.starts_with(content),
                "published rendering must remain byte-identical"
            );
            assert!(text.ends_with("\nstatus bar"));
            assert!(!text.contains("[output cut"));
            assert!(ctx.output_files().files_are_empty());

            let shown: std::collections::BTreeSet<usize> = text
                .lines()
                .skip(1)
                .take_while(|line| line.starts_with(|c: char| c.is_ascii_digit()))
                .map(|line| {
                    let (number, body) = line.split_once(':').unwrap();
                    let number: usize = number.parse().unwrap();
                    assert_eq!(body, source.lines().nth(number - 1).unwrap());
                    number
                })
                .collect();
            assert!(!shown.is_empty());
            let omitted: Vec<_> = (1..=2000).filter(|line| !shown.contains(line)).collect();
            assert!(!omitted.is_empty());
            let footer = format!("... (output truncated at 50KB, use startLine/endLine to read sections; lines {}-{} are not addressable)\n", omitted.first().unwrap(), omitted.last().unwrap());
            assert!(content.ends_with(&footer));
            assert!(text.contains(&footer));
            let guard = ctx
                .hashline_bindings()
                .capture(root.clone(), "owner")
                .unwrap();
            guard.with_binding(|binding| {
                let (_, snapshot) = binding.snapshots().iter().next().unwrap();
                assert_eq!(snapshot.coverage.seen_lines, shown);
                assert_eq!(
                    snapshot
                        .records
                        .keys()
                        .copied()
                        .collect::<std::collections::BTreeSet<_>>(),
                    shown
                );
                for line in 1..=2000 {
                    assert_eq!(snapshot.is_seen(line), shown.contains(&line), "line {line}");
                }
            });
        }
    }

    #[test]
    fn tool_output_cap_does_not_invent_envelopes_for_unbudgeted_text() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = context(temp.path(), &temp.path().join("store"));
        let original = format!(
            "shown 1 of 2 files (cap) · narrow: path\n{}",
            "symbol\n".repeat(20_000)
        );
        let response = Response::success("id", json!({"text":original}));
        let mut text = original.clone();
        cap(&ctx, "owner", "outline", &response, &mut text);
        assert!(text.starts_with("shown 1 of 2 files (cap) · narrow: path\n"));
        assert!(text.ends_with("; read it with read and a line range]"));
    }

    #[test]
    fn tool_output_cap_recounts_legacy_flat_glob_file_rows() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = context(temp.path(), &temp.path().join("store"));
        let files: Vec<_> = (0..20)
            .map(|index| format!("{}file_{index}.rs", "deep/".repeat(600)))
            .collect();
        let envelope = crate::list_envelope::ListEnvelope::new(
            20,
            crate::list_envelope::Total::Exact(30),
            crate::list_envelope::Unit::Files,
            vec![crate::list_envelope::Reason::Cap],
            &["path"],
        );
        let response = Response::success(
            "id",
            json!({"files":files,"text":format!("20 files matching *.rs\n\n{}",files.join("\n")),"files_list_envelope":envelope}),
        );
        let mut text = crate::subc_format::format_response("glob", &response, false);
        cap(&ctx, "owner", "glob", &response, &mut text);
        let shown = text
            .split_once("\n[output cut")
            .unwrap()
            .0
            .lines()
            .filter(|line| line.starts_with("deep/") && line.ends_with(".rs"))
            .count();
        assert!(shown > 0 && shown < 20);
        assert_eq!(
            text.lines().last().unwrap(),
            format!("shown {shown} of 30 files (cap) · narrow: path")
        );
        assert!(text.len() <= TEXT_LIMIT);
    }

    #[test]
    fn tool_output_cap_recounts_search_results_with_repeated_symbol_names() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = context(temp.path(), &temp.path().join("store"));
        let results: Vec<_> = (0..1000).map(|i| json!({"file":format!("src/file_{i}.rs"), "name":"shared", "kind":"function", "start_line":1, "end_line":2})).collect();
        let text = (0..1000)
            .map(|i| {
                format!(
                    "src/file_{i}.rs\n  shared [function] lines 1-2\n      {}\n\n",
                    "body ".repeat(50)
                )
            })
            .collect::<String>();
        for (unit, label) in [
            (crate::list_envelope::Unit::Results, "results"),
            (crate::list_envelope::Unit::RankedResults, "ranked results"),
        ] {
            let envelope = crate::list_envelope::ListEnvelope::new(
                1000,
                crate::list_envelope::Total::Exact(2000),
                unit,
                vec![crate::list_envelope::Reason::Cap],
                &["topK"],
            );
            let response = Response::success(
                "id",
                json!({"results":results,"text":text,"results_list_envelope":envelope}),
            );
            let mut text = crate::subc_format::format_response("search", &response, false);
            cap(&ctx, "owner", "search", &response, &mut text);
            let shown = text
                .split_once("\n[output cut")
                .unwrap()
                .0
                .lines()
                .filter(|line| line.starts_with("  shared ["))
                .count();
            assert!(shown > 0 && shown < 1000);
            assert_eq!(
                text.lines().last().unwrap(),
                format!("shown {shown} of 2000 {label} (cap) · narrow: topK")
            );
            assert!(text.len() <= TEXT_LIMIT);
        }
    }

    #[test]
    fn tool_output_cap_weights_coalesced_callers_and_unresolved_tree_children() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = context(temp.path(), &temp.path().join("store"));
        for (key, row, weight) in [
            ("callers_list_envelope", "  ↳ run:9, 12\n", 2),
            ("callers_list_envelope", "  ↳ operator []:9, 12\n", 2),
            (
                "tree_list_envelope",
                "  ↳ + 5 unresolved external calls: a, b\n",
                5,
            ),
        ] {
            let total = 10_000 * weight;
            let envelope = format!("shown {total} of {} items (cap) · narrow: depth", total + 1);
            let mut text = format!("root\n{}\n{envelope}", row.repeat(10_000));
            let response = Response::success("id", json!({key:{}}));
            cap(&ctx, "owner", "callgraph", &response, &mut text);
            let count = text
                .split_once("\n[output cut")
                .unwrap()
                .0
                .lines()
                .filter(|line| line.starts_with("  ↳ "))
                .count()
                * weight;
            assert!(count > 0 && count < total);
            assert_eq!(
                text.lines().last().unwrap(),
                format!("shown {count} of {} items (cap) · narrow: depth", total + 1)
            );
        }
    }

    #[test]
    fn tool_output_cap_does_not_count_an_unreached_inspect_section() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = context(temp.path(), &temp.path().join("store"));
        let mut text = format!("Dead code:\n{}\nshown 10000 of 20000 items (cap) · narrow: scope\n  generated: 10:\n{}\nshown 10 of 20 items (cap) · narrow: scope",
            "  src/main.rs::unused\n".repeat(10_000), "    generated.rs::unused\n".repeat(10));
        let envelope = crate::list_envelope::ListEnvelope::new(
            10,
            crate::list_envelope::Total::Exact(20),
            crate::list_envelope::Unit::Items,
            vec![crate::list_envelope::Reason::Cap],
            &["scope"],
        );
        let response = Response::success(
            "id",
            json!({"details":{"dead_code_generated_list_envelope":envelope}}),
        );
        cap(&ctx, "owner", "inspect", &response, &mut text);
        assert!(text.ends_with("shown 0 of 20 items (cap) · narrow: scope"));
        assert!(text.len() <= TEXT_LIMIT);
    }

    #[test]
    fn tool_output_cap_owner_reads_range_while_confined_foreign_session_refused() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let ctx = context(&root, &temp.path().join("store"));
        let original = format!("first\nsecond\n{}", "later\n".repeat(20000));
        let mut text = original.clone();
        cap(
            &ctx,
            "owner",
            "zoom",
            &Response::success("id", json!({})),
            &mut text,
        );
        let path = saved_path(&text);
        let request = |session: &str| crate::protocol::RawRequest {
            id: "read-cap".into(),
            command: "read".into(),
            lsp_hints: None,
            session_id: Some(session.into()),
            params: json!({"file":path, "start_line":2,"end_line":2}),
        };
        let response = crate::context::confinement::with_root(&ctx, "read-cap", || {
            Ok(crate::commands::read::handle_read(&request("owner"), &ctx))
        })
        .unwrap();
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["content"], "2: second\n");
        let foreign = crate::commands::read::handle_read(&request("foreign"), &ctx);
        assert!(!foreign.success, "{foreign:?}");
        // A second context for the same session can recover a persisted result.
        let restored = context(&root, &temp.path().join("store"));
        let restored_read = crate::commands::read::handle_read(&request("owner"), &restored);
        assert!(restored_read.success, "{restored_read:?}");
        assert_eq!(restored_read.data["content"], "2: second\n");
        assert!(!crate::commands::read::handle_read(&request("foreign"), &restored).success);
        ctx.with_force_restrict("read-cap", || {
            assert!(ctx
                .validate_read_path("read-cap", "foreign", &path)
                .is_err());
        });
        drop(restored);
        cleanup_expired(&ctx.harness_dir(), std::time::Duration::ZERO);
        assert!(!path.exists());
    }

    #[test]
    fn tool_output_cap_saved_file_limit_refuses_instead_of_claiming_full_result() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = context(temp.path(), &temp.path().join("store"));
        let mut text = "x".repeat(SAVED_FILE_LIMIT + 1);
        cap(
            &ctx,
            "owner",
            "zoom",
            &Response::success("id", json!({})),
            &mut text,
        );
        assert!(text.len() <= TEXT_LIMIT);
        assert_eq!(
            SAVE_FAILED_TRAILER,
            "[output cut at 50 KB of <total> KB; the full result could not be saved: <reason>]"
        );
        assert!(
            text.starts_with(&"x".repeat(38_000)),
            "save failure must retain useful output"
        );
        assert!(text.ends_with("[output cut at 50 KB of 65536.0 KB; the full result could not be saved: full tool result exceeds the 64 MiB saved-file limit]"));
        assert!(!text.contains("full result saved"));
        assert!(ctx.output_files().files_are_empty());
    }

    #[test]
    fn tool_output_cap_golden() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = context(temp.path(), &temp.path().join("store"));
        let mut text = format!("header\n{}", "x".repeat(65536 - 7));
        cap(
            &ctx,
            "owner",
            "conflicts",
            &Response::success("id", json!({})),
            &mut text,
        );
        let path = saved_path(&text);
        let (prefix, trailer) = text.rsplit_once("\n[output cut").unwrap();
        let long_line = prefix.strip_prefix("header\n").unwrap();
        assert!(long_line.len() >= 38_000);
        assert!(long_line.bytes().all(|byte| byte == b'x'));
        let normalized = format!("header\n<long-line prefix>\n[output cut{trailer}")
            .replace(&path.display().to_string(), "<path>");
        assert_eq!(
            normalized,
            include_str!("../../aft/tests/fixtures/tool-result-cap.txt").trim_end()
        );
    }

    #[test]
    fn tool_output_cap_header_and_two_megabyte_line_keep_useful_utf8_prefix() {
        let original = format!("header\n{}", "界".repeat(700_000));
        let mut text = original.clone();
        render_cut(&mut text, "[trailer]", "");
        let prefix = text.strip_suffix("\n[trailer]").unwrap();
        assert!(prefix.len() >= 38_400 && prefix.len() <= 51_200);
        assert!(original.starts_with(prefix));
        assert!(!prefix.contains('\u{fffd}'));
    }

    #[test]
    fn tool_output_cap_read_access_fast_paths_do_not_canonicalize_ordinary_paths() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = context(temp.path(), &temp.path().join("store"));
        let files = ctx.output_files();
        let ordinary = temp.path().join("ordinary.txt");
        files.restore(&ctx, "owner", &ordinary);
        assert!(!files.is_result_path(&ctx, &ordinary));
        assert!(files.owner(&ordinary).is_none());
        assert!(files.read("owner", &ordinary).is_none());
        assert_eq!(files.canonicalizations(), 0);
        let mut text = "row\n".repeat(20_000);
        cap(
            &ctx,
            "owner",
            "zoom",
            &Response::success("id", json!({})),
            &mut text,
        );
        let path = saved_path(&text);
        let before = files.canonicalizations();
        for _ in 0..50 {
            files.restore(&ctx, "owner", &path);
            assert!(files.is_result_path(&ctx, &path));
            assert_eq!(files.owner(&path).as_deref(), Some("owner"));
        }
        assert_eq!(files.canonicalizations(), before);
        let restored = context(temp.path(), &temp.path().join("store"));
        assert!(restored.output_files().is_result_path(&restored, &path));
        let before = restored.output_files().canonicalizations();
        assert!(before > 0, "a new context must resolve its root once");
        for _ in 0..50 {
            assert!(restored.output_files().is_result_path(&restored, &path));
        }
        assert_eq!(restored.output_files().canonicalizations(), before);
    }

    #[test]
    fn tool_output_cap_read_rejects_replacement_with_identical_size_and_times() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = context(temp.path(), &temp.path().join("store"));
        let original = "x".repeat(60_000);
        let mut text = original.clone();
        cap(
            &ctx,
            "owner",
            "zoom",
            &Response::success("id", json!({})),
            &mut text,
        );
        let path = saved_path(&text);
        assert_eq!(
            ctx.output_files().read("owner", &path).unwrap().unwrap(),
            original.as_bytes()
        );
        crate::file_identity::replace_keeping_times(&path, &vec![b'y'; original.len()]);
        ctx.output_files().restore(&ctx, "owner", &path);
        assert!(ctx.output_files().read("owner", &path).unwrap().is_err());
    }

    #[test]
    fn tool_output_cap_read_stops_when_an_open_result_outgrows_the_limit() {
        use std::io::Read as _;
        let temp = tempfile::tempdir().unwrap();
        let ctx = context(temp.path(), &temp.path().join("store"));
        let mut text = "x".repeat(60_000);
        cap(
            &ctx,
            "owner",
            "zoom",
            &Response::success("id", json!({})),
            &mut text,
        );
        let path = saved_path(&text);
        let mut open = ctx.output_files().open("owner", &path).unwrap().unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(crate::output_store::SAVED_FILE_LIMIT as u64 + 1)
            .unwrap();
        let error = open.read_to_end(&mut Vec::new()).unwrap_err();
        assert_eq!(error.to_string(), "tool result exceeds saved-file limit");
    }

    #[cfg(unix)]
    #[test]
    fn tool_output_cap_read_refuses_symlink_and_hardlink_replacements() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = context(temp.path(), &temp.path().join("store"));
        let mut text = "x".repeat(60_000);
        cap(
            &ctx,
            "owner",
            "zoom",
            &Response::success("id", json!({})),
            &mut text,
        );
        let path = saved_path(&text);
        let renamed = path.with_extension("original");
        std::fs::rename(&path, &renamed).unwrap();
        std::os::unix::fs::symlink(&renamed, &path).unwrap();
        assert!(ctx.output_files().read("owner", &path).unwrap().is_err());
        std::fs::remove_file(&path).unwrap();
        std::fs::hard_link(&renamed, &path).unwrap();
        assert!(ctx.output_files().read("owner", &path).unwrap().is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tool_output_cap_saved_results_do_not_hold_file_descriptors() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = context(temp.path(), &temp.path().join("store"));
        let mut paths = Vec::new();
        for _ in 0..20 {
            let mut text = "row\n".repeat(20_000);
            cap(
                &ctx,
                "owner",
                "zoom",
                &Response::success("id", json!({})),
                &mut text,
            );
            paths.push(saved_path(&text));
        }
        let descriptors: Vec<_> = std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .flatten()
            .filter_map(|entry| std::fs::read_link(entry.path()).ok())
            .filter(|target| paths.contains(target))
            .collect();
        assert!(
            descriptors.is_empty(),
            "saved files still open: {descriptors:?}"
        );
        for path in paths {
            assert!(ctx.output_files().read("owner", &path).unwrap().is_ok());
        }
    }

    #[test]
    fn tool_output_cap_save_failure_bounds_oversized_reason_without_losing_body() {
        let trailer = save_failed_trailer(
            SAVE_FAILED_TRAILER,
            "68.4",
            &format!("{}\nreason", "界".repeat(30_000)),
        );
        // Rows long enough that the byte limit, not the line limit, cuts.
        let row = format!("{}\n", "b".repeat(39));
        let mut text = row.repeat(20_000);
        render_cut(&mut text, &trailer, "");
        assert!(text.len() <= 51_200);
        assert!(text.starts_with(&row.repeat(900)));
        assert_eq!(text.lines().last().unwrap(), trailer);
    }

    #[test]
    fn tool_output_cap_retention_cleans_live_and_restarted_artifacts() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = context(temp.path(), &temp.path().join("store"));
        let mut text = "row\n".repeat(20_000);
        cap(
            &ctx,
            "owner",
            "zoom",
            &Response::success("id", json!({})),
            &mut text,
        );
        let path = saved_path(&text);
        let mut restarted = "orphaned row\n".repeat(20_000);
        {
            let other = context(temp.path(), &temp.path().join("store"));
            cap(
                &other,
                "restarted",
                "zoom",
                &Response::success("id", json!({})),
                &mut restarted,
            );
        }
        let persisted = saved_path(&restarted);
        cleanup_expired(&ctx.harness_dir(), std::time::Duration::from_secs(3600));
        assert!(path.exists() && persisted.exists());
        cleanup_expired(&ctx.harness_dir(), std::time::Duration::ZERO);
        assert!(!path.exists() && !persisted.exists());
        assert!(ctx.output_files().owner(&path).is_none());
    }

    fn make_expired(path: &Path) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH))
            .unwrap();
    }

    #[test]
    fn tool_output_cap_retention_removes_only_sessions_with_no_entries_left() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("tool-results");
        let retained = root.join("retained");
        let emptied = root.join("emptied");
        let empty = root.join("empty");
        let unknown = root.join("unknown");
        for dir in [&retained, &emptied, &empty, &unknown] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let current = retained.join("1-1-1.txt");
        std::fs::write(&current, "fresh").unwrap();
        let foreign = unknown.join("not-a-generated-name.txt");
        std::fs::write(&foreign, "unowned").unwrap();
        make_expired(&foreign);
        for dir in [&retained, &emptied] {
            let old = dir.join("1-1-2.txt");
            std::fs::write(&old, "old").unwrap();
            make_expired(&old);
        }

        let report = cleanup_expired(temp.path(), std::time::Duration::from_secs(3600));
        assert!(report.complete, "{report:?}");
        assert_eq!(report.errors, 0, "{report:?}");
        assert_eq!(report.removed, 2, "{report:?}");
        assert_eq!(report.remove_dirs, 2, "only empty sessions need rmdir");
        assert!(current.exists() && foreign.exists());
        assert!(!empty.exists() && !emptied.exists());
        assert!(!retained.join("1-1-2.txt").exists());
    }

    #[test]
    fn tool_output_cap_retention_remembers_remaining_entries_across_passes() {
        let temp = tempfile::tempdir().unwrap();
        let session = temp.path().join("tool-results").join("session");
        std::fs::create_dir_all(&session).unwrap();
        for index in 0..300 {
            std::fs::write(session.join(format!("1-1-{index}.txt")), "fresh").unwrap();
        }
        let first = cleanup_expired(temp.path(), std::time::Duration::from_secs(3600));
        assert!(!first.complete, "{first:?}");
        assert!(first.file_entries > 0, "{first:?}");
        // The resumed pass removes all entries it sees, but files retained by
        // the first pass still make the session nonempty.
        for entry in std::fs::read_dir(&session).unwrap() {
            make_expired(&entry.unwrap().path());
        }
        let second = cleanup_expired(temp.path(), std::time::Duration::from_secs(3600));
        assert!(second.complete, "{second:?}");
        assert!(second.removed > 0, "{second:?}");
        assert_eq!(first.file_entries + second.file_entries, 300);
        assert_eq!(second.remove_dirs, 0, "{second:?}");
        assert!(session.exists());
        let final_pass = cleanup_expired(temp.path(), std::time::Duration::from_secs(3600));
        assert!(!final_pass.complete, "{final_pass:?}");
        let final_pass = cleanup_expired(temp.path(), std::time::Duration::from_secs(3600));
        assert!(final_pass.complete, "{final_pass:?}");
        assert_eq!(final_pass.remove_dirs, 1, "{final_pass:?}");
        assert!(!session.exists());
    }

    fn finish_cleanup(harness: &Path) -> (usize, usize, usize) {
        let mut sessions = 0;
        let mut files = 0;
        let mut removed = 0;
        for _ in 0..20 {
            let report = cleanup_expired(harness, std::time::Duration::from_secs(3600));
            assert!(report.steps <= 256, "{report:?}");
            assert!(
                report.session_entries + report.file_entries <= report.steps,
                "{report:?}"
            );
            assert_eq!(report.errors, 0, "{report:?}");
            sessions += report.session_entries;
            files += report.file_entries;
            removed += report.removed;
            if report.complete {
                return (sessions, files, removed);
            }
        }
        panic!("bounded cleanup cursor never completed");
    }

    #[test]
    fn tool_output_cap_retention_progresses_past_256_unexpired_session_folders() {
        let temp = tempfile::tempdir().unwrap();
        let mut old = Vec::new();
        let mut fresh = Vec::new();
        for i in 0..300 {
            let dir = temp
                .path()
                .join("tool-results")
                .join(format!("session-{i}"));
            std::fs::create_dir_all(&dir).unwrap();
            let expired = dir.join("1-1-1.txt");
            let current = dir.join("1-1-2.txt");
            std::fs::write(&expired, "old").unwrap();
            std::fs::write(&current, "fresh").unwrap();
            make_expired(&expired);
            old.push(expired);
            fresh.push(current);
        }
        assert_eq!(finish_cleanup(temp.path()), (300, 600, 300));
        assert!(old.iter().all(|path| !path.exists()));
        assert!(fresh.iter().all(|path| path.exists()));
    }

    #[test]
    fn tool_output_cap_retention_progresses_past_256_unexpired_files() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("tool-results").join("session");
        std::fs::create_dir_all(&dir).unwrap();
        let mut old = Vec::new();
        let mut fresh = Vec::new();
        for i in 0..350 {
            let expired = dir.join(format!("1-1-{}.txt", i * 2));
            let current = dir.join(format!("1-1-{}.txt", i * 2 + 1));
            std::fs::write(&expired, "old").unwrap();
            std::fs::write(&current, "fresh").unwrap();
            make_expired(&expired);
            old.push(expired);
            fresh.push(current);
        }
        assert_eq!(finish_cleanup(temp.path()), (1, 700, 350));
        assert!(old.iter().all(|path| !path.exists()));
        assert!(fresh.iter().all(|path| path.exists()));
    }

    #[test]
    fn tool_output_cap_redisplayed_bash_defers_cut_until_final_rendering() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = context(temp.path(), &temp.path().join("store"));
        let body = "shell output\n".repeat(20_000);
        let mut response = Response::success("id", json!({"output":body}));
        let mut text = format!("{body}\ncompletion reminder\nstatus bar");
        crate::response_finalize::finalize_redisplayed_bash_response(
            &mut response,
            &mut text,
            &ctx,
            "owner",
            false,
        );
        assert!(text.starts_with(&body));
        assert!(
            text.len() > TEXT_LIMIT,
            "a redisplay still needs the whole body and suffix"
        );
        let original = text.clone();
        cap(&ctx, "owner", "bash", &response, &mut text);
        assert!(text.len() <= TEXT_LIMIT);
        assert_eq!(
            std::fs::read_to_string(saved_path(&text)).unwrap(),
            original
        );
    }

    // Tests of the line limit.
    mod line_limit;
}
