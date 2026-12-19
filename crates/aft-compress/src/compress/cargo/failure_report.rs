use std::collections::{HashMap, HashSet};

use super::{
    cargo_test_binary_header, failure_name, failure_name_kind, libtest_result_count,
    libtest_stdout_name, panic_line, LibtestEvent,
};

pub(super) struct Failure<'a, 'lines> {
    pub name: &'a str,
    pub section: Option<&'lines [&'a str]>,
    pub listed: bool,
    in_run: bool,
    repeated: bool,
}

#[derive(Default)]
struct FailureViews {
    counts: [usize; 3],
    occurrences: Vec<usize>,
}

#[derive(Default)]
struct FailureRun<'a> {
    views: HashMap<&'a str, FailureViews>,
    named_start: Option<usize>,
    test_count: Option<usize>,
    first_occurrence: usize,
}

pub(super) struct FailureReport<'a, 'lines> {
    consumed: Vec<bool>,
    pub occurrences: Vec<Failure<'a, 'lines>>,
}

pub(super) fn read_failures<'a, 'lines>(
    lines: &'lines [&'a str],
    headers: &[bool],
    successes: &[bool],
) -> FailureReport<'a, 'lines> {
    let mut consumed = vec![false; lines.len()];
    let mut occurrences: Vec<Failure<'a, 'lines>> = Vec::new();
    let mut run = FailureRun::default();
    let mut parents = Vec::new();
    let mut named_runs = HashSet::new();
    let mut in_list = false;
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        let trimmed = line.trim();
        let mut end = index + 1;
        if successes[index] {
            in_list = false;
        } else if cargo_test_binary_header(line).is_some() {
            let launched = FailureRun {
                named_start: Some(index),
                first_occurrence: occurrences.len(),
                ..FailureRun::default()
            };
            if run.test_count.is_some() {
                parents.push(std::mem::replace(&mut run, launched));
            } else {
                run = launched;
            }
            in_list = false;
        } else if let Some(event) = LibtestEvent::parse(line) {
            match event {
                LibtestEvent::Start(count) => {
                    // A child run without a Cargo launcher still needs its own
                    // views. The parent's final list can follow the child's verdict.
                    if run.test_count.is_some() {
                        parents.push(std::mem::take(&mut run));
                    }
                    if run.named_start.is_none() {
                        run.views.clear();
                        run.first_occurrence = occurrences.len();
                    }
                    run.test_count = Some(count);
                }
                LibtestEvent::Result(counts) => {
                    // Only an exact copy of a complete named run can replace
                    // its failures, including any from children in that copy.
                    if let Some(start) = run.named_start {
                        if run.test_count.is_some()
                            && run.test_count == libtest_result_count(&counts)
                            && !named_runs.insert(&lines[start..=index])
                        {
                            for failure in &mut occurrences[run.first_occurrence..] {
                                failure.repeated = true;
                            }
                        }
                    }
                    run = parents.pop().unwrap_or_default();
                }
            }
            in_list = false;
        } else if headers[index] {
            in_list = true;
            consumed[index] = true;
        } else if let Some(name) = failure_name(trimmed, in_list) {
            let kind = failure_name_kind(trimmed);
            let views = run.views.entry(name).or_default();
            let ordinal = views.counts[kind];
            views.counts[kind] += 1;
            // A status, a stdout block, and a list row describe one failure
            // within a run. Repeated rows of the same kind add occurrences.
            if ordinal == views.occurrences.len() {
                views.occurrences.push(occurrences.len());
                occurrences.push(Failure {
                    name,
                    section: None,
                    listed: false,
                    in_run: run.named_start.is_some() || run.test_count.is_some(),
                    repeated: false,
                });
            }
            let failure = &mut occurrences[views.occurrences[ordinal]];
            if kind == 1 {
                in_list = false;
                if libtest_stdout_name(line).is_some() {
                    end = failure_section_end(lines, headers, successes, index);
                    failure.section = Some(&lines[index..end]);
                }
            }
            failure.listed |= kind == 2;
            consumed[index..end].fill(true);
        } else if !trimmed.is_empty() {
            in_list = false;
        }
        index = end;
    }
    FailureReport {
        consumed,
        occurrences,
    }
}

fn failure_section_end(
    lines: &[&str],
    headers: &[bool],
    successes: &[bool],
    start: usize,
) -> usize {
    (start + 1..lines.len())
        .find(|&index| {
            libtest_stdout_name(lines[index]).is_some()
                || lines[index].trim_start().starts_with("test result:")
                || headers[index]
                || successes[index]
        })
        .unwrap_or(lines.len())
}

impl<'a, 'lines> FailureReport<'a, 'lines> {
    pub fn select_excerpts(self) -> (Vec<Failure<'a, 'lines>>, Vec<bool>) {
        (select_failure_excerpts(self.occurrences), self.consumed)
    }
}

fn select_failure_excerpts<'a, 'lines>(
    occurrences: Vec<Failure<'a, 'lines>>,
) -> Vec<Failure<'a, 'lines>> {
    let mut selected: Vec<Failure<'a, 'lines>> = Vec::new();
    let mut by_thread = HashMap::<_, usize>::new();
    for failure in occurrences {
        if failure.repeated {
            continue;
        }
        let Some(section) = failure.section else {
            selected.push(failure);
            continue;
        };
        let thread_key = panic_thread_line(section).map(|line| (failure.name, line));
        // A wrapper can echo a piece of the log without any launch line.
        // Match a partial copy by its concrete panic thread and shared body,
        // rather than by a name that another binary can also report.
        let partial_copy = thread_key
            .and_then(|key| by_thread.get(&key).copied())
            .filter(|&at| {
                let earlier = &selected[at];
                let earlier_section = earlier.section.unwrap();
                (!earlier.in_run || !failure.in_run)
                    && (extends_section(section, earlier_section)
                        || extends_section(earlier_section, section))
            });
        if let Some(at) = partial_copy {
            let earlier = &mut selected[at];
            if extends_section(earlier.section.unwrap(), section) {
                earlier.section = Some(section);
            }
            earlier.in_run |= failure.in_run;
        } else {
            let at = selected.len();
            if let Some(key) = thread_key {
                by_thread.entry(key).or_insert(at);
            }
            selected.push(failure);
        }
    }
    selected
}

fn panic_thread_line<'a>(section: &[&'a str]) -> Option<&'a str> {
    let line = section[panic_line(section)?].trim();
    let (thread, _) = line.split_once(") panicked at")?;
    let (_, id) = thread.rsplit_once(" (")?;
    id.parse::<u64>().ok()?;
    Some(line)
}

fn extends_section(prefix: &[&str], section: &[&str]) -> bool {
    let mut body = section.iter().filter(|line| !line.trim().is_empty());
    prefix
        .iter()
        .filter(|line| !line.trim().is_empty())
        .all(|line| body.next() == Some(line))
}
