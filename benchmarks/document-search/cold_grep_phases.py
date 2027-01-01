#!/usr/bin/env python3
"""Instrument a disposable source checkout for the cold_grep.py benchmark.

Run once before building; build both the parent and its document reader from
this checkout. The extra protocol bytes are for measurement, not production.
"""

import argparse
from pathlib import Path


class Source:
    def __init__(self, path):
        self.path = Path("crates") / path
        self.text = self.path.read_text(encoding="utf-8")

    def replace(self, old, new):
        if self.text.count(old) != 1:
            raise ValueError(f"{self.path}: not a unique anchor: {old!r}")
        self.text = self.text.replace(old, new)
        return self

    def add_after(self, anchor, text):
        return self.replace(anchor, anchor + text)

    def write(self):
        self.path.write_text(self.text, encoding="utf-8", newline="\n")


def instrument(request_seconds):
    documents = "aft-documents/src/"
    index = "aft-index/src/"
    tools = "aft-tools/src/commands/"
    lib = Source(documents + "lib.rs").add_after("mod cache;\n", "pub mod grep_profile;\n")
    transport = Source(documents + "process/transport.rs").add_after(
        "use crate::cache::Cached;\n", "use crate::grep_profile::*;\n"
    ).add_after(
        "    pub(super) fn start(deadline: Instant) -> io::Result<Self> {\n",
        "        let _time = Timer::start(&START);\n",
    ).replace(
        "        let written = wire::write_request(",
        "        let sending = Timer::start(&SEND);\n        let written = wire::write_request(",
    ).add_after(
        "            transfer.operation.edit_text(),\n        );\n", "        drop(sending);\n",
    ).replace(
        "send_answer(tx, written.and_then(|()| wire::read_answer(&mut output)))",
        """send_answer(tx, written.and_then(|()| {
                    let receive = Timer::start(&RECEIVE);
                    let mut parsing = [0; 8];
                    output.read_exact(&mut parsing)?;
                    let answer = wire::read_answer(&mut output);
                    drop(receive);
                    record(&PARSE, u64::from_le_bytes(parsing));
                    answer
                }))""",
    )
    child = Source(documents + "process/child.rs").replace(
        "        let answer = crate::read(request.format, &bytes, &request.limits);\n",
        """        let parsing = std::time::Instant::now();
        let answer = crate::read(request.format, &bytes, &request.limits);
        output.write_all(&(parsing.elapsed().as_nanos() as u64).to_le_bytes())?;
""",
    )
    cache = Source(documents + "cache.rs").add_after(
        "use crate::scans::ScanLayer;\n", "use crate::grep_profile::*;\n",
    ).add_after(
        "    pub(crate) fn get(&self) -> Option<Cached> {\n", "        let _time = Timer::start(&CACHE_GET);\n",
    ).replace(
        "        let bytes = encode(&result.as_ref().map(Arc::as_ref))?;\n",
        """        let bytes = {
            let _time = Timer::start(&CACHE_ENCODE);
            encode(&result.as_ref().map(Arc::as_ref))?
        };
""",
    ).add_after(
        "        let path = self.root.join(shard);\n", "        let setup = Timer::start(&CACHE_SETUP);\n",
    ).replace(
        "        lock.lock()?;\n",
        """        drop(setup);
        {
            let _time = Timer::start(&CACHE_LOCK);
            lock.lock()?;
        }
        let setup = Timer::start(&CACHE_SETUP);
""",
    ).add_after(
        "        let dir = root.open_dir_at(OsStr::new(shard))?;\n", "        drop(setup);\n",
    ).replace(
        "        atomic_replace_with_hooks(dir, name, bytes, ReplaceSync::None, &mut NoReplaceHooks)?;\n",
        "        let _time = Timer::start(&CACHE_PUBLISH);\n        atomic_replace_with_hooks(dir, name, bytes, ReplaceSync::None, &mut NoReplaceHooks)?;\n",
    )
    source = Source(index + "document_list/source.rs").add_after(
        "        aft_base::bounded_io::run(path, Some(deadline), move |path| {\n            let mut bytes = Vec::new();\n",
        "            let reading = aft_documents::grep_profile::Timer::start(&aft_documents::grep_profile::SOURCE_IO);\n",
    ).add_after(
        "            let content = ContentKey::of(&bytes);\n", "            drop(reading);\n",
    )
    identities = Source(index + "document_list.rs").add_after(
        "    fn with_text(mut self, text: &DocumentText) -> Self {\n",
        "        let _time = aft_documents::grep_profile::Timer::start(&aft_documents::grep_profile::FOLD);\n",
    )
    opened = Source(tools + "grep/documents.rs").add_after(
        "use aft_documents::Format;\n", "use aft_documents::grep_profile::*;\n",
    ).replace(
        "                let (file, _) = checked_file(&path)?;\n",
        "                let _time = Timer::start(&SOURCE_IO);\n                let (file, _) = checked_file(&path)?;\n",
    ).replace(
        "        crate::bounded_io::run(path, Some(deadline), |path| checked(&path)?.prepare())",
        """        crate::bounded_io::run(path, Some(deadline), |path| {
            let _time = Timer::start(&SOURCE_IO);
            checked(&path)?.prepare()
        })""",
    )
    visit = Source(index + "grep_executor/documents/visit.rs").add_after(
        "use aft_documents::{DocumentText, Format};\n", "use aft_documents::grep_profile::*;\n",
    ).replace(
        "    let candidates = scope::candidates(",
        "    let discovery = Timer::start(&DISCOVERY);\n    let candidates = scope::candidates(",
    ).add_after(
        "        reuse_walk,\n    )?;\n", "    drop(discovery);\n",
    ).replace(
        "            let _ = list.publish(&cache, &root);\n",
        "            let _time = Timer::start(&LIST);\n            let _ = list.publish(&cache, &root);\n",
    ).replace(
        "    Some(result)\n", "    dump();\n    Some(result)\n",
    ).replace(
        "            visit(path, &text);\n",
        "            let _time = Timer::start(&MATCH);\n            visit(path, &text);\n",
    )
    for file in (lib, transport, child, cache, source, identities, opened, visit):
        file.write()
    Path("crates", documents, "grep_profile.rs").write_text(PROFILE, encoding="utf-8", newline="\n")
    if request_seconds:
        Source("aft-tools/src/bounded_io_command.rs").replace(
            'let duration = if req.command == "grep" {\n        FALLBACK_WALK_BUDGET',
            'let duration = if req.command == "grep" {\n'
            f'        FALLBACK_WALK_BUDGET.max(std::time::Duration::from_secs({request_seconds}))',
        ).write()
        Source(tools + "document.rs").replace(
            "let ceiling = now + Duration::from_secs(20);",
            f"let ceiling = now + Duration::from_secs({request_seconds});",
        ).write()


PROFILE = """\
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

pub struct Metric {
    time: AtomicU64,
    count: AtomicU64,
}

const fn metric() -> Metric {
    Metric { time: AtomicU64::new(0), count: AtomicU64::new(0) }
}

macro_rules! metrics {
    ($($name:ident),+) => {
        $(pub static $name: Metric = metric();)+

        pub fn dump() {
            let rows = [$((stringify!($name), &$name)),+];
            let phases = rows.map(|(name, metric)| {
                let count = metric.count.load(Relaxed);
                let ms = metric.time.load(Relaxed) as f64 / 1e6;
                format!("{name}={ms:.2}ms/{count}")
            });
            eprintln!("document_grep_phases {}", phases.join(" "));
        }
    }
}

metrics!(START, SEND, RECEIVE, PARSE, FOLD, CACHE_GET, CACHE_ENCODE, CACHE_SETUP,
         CACHE_LOCK, CACHE_PUBLISH, SOURCE_IO, DISCOVERY, MATCH, LIST);

pub struct Timer(&'static Metric, Instant);

impl Timer {
    pub fn start(metric: &'static Metric) -> Self {
        Self(metric, Instant::now())
    }
}

pub fn record(metric: &'static Metric, nanos: u64) {
    metric.time.fetch_add(nanos, Relaxed);
    metric.count.fetch_add(1, Relaxed);
}

impl Drop for Timer {
    fn drop(&mut self) {
        record(self.0, self.1.elapsed().as_nanos() as u64);
    }
}
"""


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    budget = parser.add_mutually_exclusive_group()
    budget.add_argument("--long-request", action="store_true", help="use a 90-second request budget")
    budget.add_argument("--request-seconds", type=int, help="extend the grep request budget without changing the reader limits")
    args = parser.parse_args()
    if args.request_seconds is not None and args.request_seconds < 20:
        parser.error("--request-seconds must be at least 20 to preserve the default document search ceiling")
    instrument(90 if args.long_request else args.request_seconds)
