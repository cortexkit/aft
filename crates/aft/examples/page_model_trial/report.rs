use std::{
    env,
    fmt::Write as _,
    fs,
    io::Write as _,
    path::Path,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use aft::{
    config::Config,
    context::AppContext,
    parser::TreeSitterProvider,
    protocol::{RawRequest, Response},
};
use aft_documents::{DocumentReader, DocumentText, Format, Locator};
use aft_store::ContentKey;
use aft_tools::commands::{grep::handle_grep, read::handle_read};
use serde_json::{json, Value};

use super::{
    isolation::Args,
    relay::{Record, Relay},
    Result,
};

pub fn run(args: Args) -> Result<bool> {
    let root = env::current_dir()?.join("project");
    fs::create_dir(&root)?;
    DocumentReader::set_executable_for_test(args.aft.clone());
    let ctx = aft_tools::tools_test_support::test_context(
        Box::new(TreeSitterProvider::new()),
        Config {
            project_root: Some(root.clone()),
            storage_dir: Some(
                env::var_os("AFT_STORAGE_DIR")
                    .ok_or("missing isolated storage")?
                    .into(),
            ),
            documents_scans: true,
            ..Default::default()
        },
    );
    let relay = Relay::start(&args)?;
    ctx.app()
        .set_subc_connection_file(relay.daemon.path.clone());
    let results = tempfile::Builder::new()
        .prefix("trial-")
        .tempdir_in(&args.out)?
        .keep();
    println!(
        "Writing Markdown and engine replies to {}",
        results.display()
    );
    let mut ok = true;
    for (index, pdf) in args.pdfs.iter().enumerate() {
        let stem = format!("{:03}", index + 1);
        let answers = results.join(format!("{stem}.answers"));
        fs::create_dir(&answers)?;
        let file = root.join(format!("{stem}.pdf"));
        fs::copy(pdf, &file)?;
        let mut report = Report(fs::File::create(results.join(format!("{stem}.md")))?);
        report.show(&format!(
            "# Page model trial: {}\n\nMode: {}. Search literal: {:?}.\n\n",
            pdf.display(),
            if args.fake { "fake" } else { "kit" },
            args.word
        ))?;
        match pdf_trial(&ctx, &file, &answers, &mut report, &relay, &args) {
            Ok(found) => ok &= found,
            Err(error) => {
                report.show(&format!("\nTrial error: {error}\n"))?;
                ok = false;
            }
        }
    }
    relay.daemon.finish();
    Ok(ok)
}

fn pdf_trial(
    ctx: &AppContext,
    file: &Path,
    answers: &Path,
    report: &mut Report,
    relay: &Relay,
    args: &Args,
) -> Result<bool> {
    let cache = aft::root_cache::cache_root(&ctx.config());
    let bytes = fs::read(file)?;
    let content = ContentKey::of(&bytes);
    let reader = DocumentReader::global();
    // Load native page boundaries through the confined reader; measured read
    // calls start before OCR and table detection, not before parsing the PDF.
    let base = reader
        .read(
            &cache,
            Format::Pdf,
            content,
            bytes,
            Instant::now() + Duration::from_secs(30),
        )?
        .ok_or("native PDF reader did not return within 30 seconds")?;
    let pages = page_starts(&base);
    if pages.is_empty() || base.scan_candidates().next().is_none() {
        return Err("no scanned PDF pages found".into());
    }
    #[cfg(target_os = "linux")]
    for page in base.scan_candidates() {
        reader.keep_trial_geometry_for_test(&cache, content, page.number, &base);
    }
    let mut ok = true;
    let mut fake_table_seen = false;
    for (number, _) in pages {
        let start = relay.phase(answers, format!("page-{number:03}"));
        let PageRead {
            first,
            last,
            first_time,
            final_time,
            polls,
            timed_out,
        } = poll_page(ctx, file, &cache, content, &base, number)?;
        let records = relay.since(start);
        let mut md = format!("## Page {number}\n\nFirst answer: {first_time:.3?}. Final answer: {final_time:.3?} elapsed, {polls} read(s).\n\n");
        if timed_out {
            md.push_str("Still pending at the three-minute deadline.\n\n");
        }
        if polls > 1 {
            show_text(&mut md, "First read", &first);
        }
        show_answer(&mut md, "Final read", &last, "content");
        show_records(&mut md, &records);
        report.show(&md)?;
        ok &= !timed_out && last.success && records.iter().all(|r| r.problem.is_none());
        if args.fake {
            fake_table_seen |= answer_text(&last, "content").contains(super::isolation::FAKE_WORD)
                && records
                    .iter()
                    .any(|r| r.method == "page.layout" && r.file.is_some())
                && records
                    .iter()
                    .any(|r| r.method == "page.read" && r.file.is_some());
        }
    }
    let start = relay.phase(answers, "after-pages".into());
    let grep = handle_grep(
        &request(
            "grep",
            json!({"path": file, "pattern": regex::escape(&args.word)}),
        ),
        ctx,
    );
    let hits = grep.data["total_matches"].as_u64().unwrap_or(0);
    let mut md = format!("## Grep and read again\n\nGrep matches: {hits}.\n\n");
    show_answer(&mut md, "Grep", &grep, "text");
    let after = handle_read(&request("read-after-grep", json!({"file": file})), ctx);
    show_answer(
        &mut md,
        "Read after grep (normal output limits)",
        &after,
        "content",
    );
    let records = relay.since(start);
    show_records(&mut md, &records);
    ok &= grep.success
        && hits > 0
        && after.success
        && (!args.fake || fake_table_seen)
        && records.iter().all(|r| r.problem.is_none());
    let _ = writeln!(
        md,
        "Observation: {}.\n",
        if ok {
            "completed; grep found the selected literal"
        } else {
            "check pending reads, replies, or grep above"
        }
    );
    report.show(&md)?;
    Ok(ok)
}

fn page_starts(doc: &DocumentText) -> Vec<(u32, u32)> {
    doc.parts
        .iter()
        .filter_map(|part| match part.locator {
            Locator::Page { number } => Some((number, part.first_line)),
            _ => None,
        })
        .collect()
}

fn request(id: &str, params: Value) -> RawRequest {
    RawRequest {
        id: id.into(),
        command: id.split('-').next().unwrap().into(),
        lsp_hints: None,
        session_id: Some("page-model-trial".into()),
        params,
    }
}

fn read_page(ctx: &AppContext, file: &Path, doc: &DocumentText, page: u32) -> Result<Response> {
    let pages = page_starts(doc);
    let index = pages
        .iter()
        .position(|(number, _)| *number == page)
        .ok_or("page disappeared from the saved reading")?;
    let start = pages[index].1;
    let end = pages
        .get(index + 1)
        .map_or(doc.text.lines().count(), |(_, next)| (*next - 1) as usize);
    Ok(handle_read(
        &request(
            &format!("read-{page}"),
            json!({"file": file, "start_line": start, "end_line": end}),
        ),
        ctx,
    ))
}

struct PageRead {
    first: String,
    last: Response,
    first_time: Duration,
    final_time: Duration,
    polls: usize,
    timed_out: bool,
}

fn poll_page(
    ctx: &AppContext,
    file: &Path,
    cache: &Path,
    content: ContentKey,
    base: &Arc<DocumentText>,
    page: u32,
) -> Result<PageRead> {
    let start = Instant::now();
    let deadline = start + Duration::from_secs(180);
    let read = || {
        let doc = DocumentReader::global().with_saved_scans(cache, content, Arc::clone(base));
        read_page(ctx, file, &doc, page)
    };
    let mut last =
        aft_base::work_deadline::run(deadline, read).map_err(|_| "first page read timed out")??;
    let first_time = start.elapsed();
    let first = answer_text(&last, "content").to_owned();
    let mut last_time = first_time;
    let mut polls = 1;
    while pending(&last) {
        let pause = Duration::from_millis(250);
        if Instant::now() + pause >= deadline {
            break;
        }
        thread::sleep(pause);
        let Ok(next) = aft_base::work_deadline::run(deadline, read) else {
            break;
        };
        last = next?;
        last_time = start.elapsed();
        polls += 1;
    }
    let timed_out = pending(&last);
    Ok(PageRead {
        first,
        last,
        first_time,
        final_time: last_time,
        polls,
        timed_out,
    })
}

fn pending(answer: &Response) -> bool {
    let text = answer_text(answer, "content");
    answer.data["document_scan_pages_pending"]
        .as_u64()
        .unwrap_or(0)
        > 0
        || text.lines().any(|line| {
            line.starts_with("This page is still being checked for tables")
                || line.starts_with("These pages are still being checked for tables")
                || line.contains("still being read. Read the page again")
        })
}

fn answer_text<'a>(answer: &'a Response, field: &str) -> &'a str {
    answer.data[field]
        .as_str()
        .or_else(|| answer.data["message"].as_str())
        .unwrap_or("(no text)")
}

fn show_answer(md: &mut String, title: &str, answer: &Response, field: &str) {
    show_text(md, title, answer_text(answer, field));
}

fn show_text(md: &mut String, title: &str, text: &str) {
    let _ = writeln!(md, "### {title}\n");
    for line in text.lines() {
        let _ = writeln!(md, "    {line}");
    }
    md.push('\n');
}

fn show_records(md: &mut String, records: &[Record]) {
    let _ = writeln!(md, "Engine requests: {}\n", records.len());
    for r in records {
        let _ = write!(md, "- `{}`: {:.3?}", r.method, r.elapsed);
        if let Some(file) = &r.file {
            let _ = write!(md, " — `{file}`");
        }
        if let Some(problem) = &r.problem {
            let _ = write!(md, " — {problem}");
        }
        md.push('\n');
    }
    md.push('\n');
}

struct Report(fs::File);

impl Report {
    fn show(&mut self, text: &str) -> Result<()> {
        self.0.write_all(text.as_bytes())?;
        print!("{text}");
        Ok(())
    }
}
