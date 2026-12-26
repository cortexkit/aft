//! A pass reads the changed files' facts, stores them, and works the project's
//! answer out once from every file's stored facts. An answer over the changed
//! files alone would be thrown away, so no pass may spend time on one, and
//! leaving it out may not change what is stored.

use super::super::oxc_engine::CROSS_FILE_ANALYSES;
use super::super::scanners::{cycles, duplicates, source_text};
use super::*;
use crate::config::Config;
use crate::parser::SymbolCache;
use std::sync::RwLock;

const CATEGORIES: [InspectCategory; 3] = [
    InspectCategory::UnusedExports,
    InspectCategory::Cycles,
    InspectCategory::Duplicates,
];

/// A function long and costly enough to be reported when two files have it.
const COPIED: &str = "export function copied(rows: number[]) {
  const totals = [];
  for (const row of rows) {
    if (row > 10) {
      totals.push(row * 2);
    } else {
      totals.push(row + 1);
    }
  }
  console.log(totals.length, rows.length);
  return totals;
}
";

/// The files of [`Project::new`], all of them TypeScript.
const FILES: usize = 4;

struct Project {
    _dir: tempfile::TempDir,
    /// Outside the project, so that no scan can list the cache as a source.
    _cache: tempfile::TempDir,
    snapshot: InspectSnapshot,
}

impl Project {
    /// One import cycle, one copied function and unused exports.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(dir.path());
        let snapshot = InspectSnapshot::new(
            root.clone(),
            cache.path().join("inspect"),
            Arc::new(Config {
                project_root: Some(root.clone()),
                ..Config::default()
            }),
            Arc::new(RwLock::new(SymbolCache::new())),
        );
        let project = Self {
            _dir: dir,
            _cache: cache,
            snapshot,
        };
        project.write(
            "src/a.ts",
            "import { b } from './b';\nexport const a = b;\n",
        );
        project.write(
            "src/b.ts",
            "import { a } from './a';\nexport const b = a;\n",
        );
        project.write("src/c.ts", COPIED);
        project.write("src/d.ts", COPIED);
        project
    }

    fn write(&self, file: &str, text: impl AsRef<[u8]>) -> PathBuf {
        let path = self.snapshot.project_root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    /// The project's answer and the project answers worked out for it. A new
    /// manager each time, so only the cache on disk carries over.
    fn run(&self, category: InspectCategory) -> (Value, Work) {
        run(&self.snapshot, category)
    }

    fn run_without_cache(&self, category: InspectCategory) -> Value {
        let cache = tempfile::tempdir().unwrap();
        let mut snapshot = self.snapshot.clone();
        snapshot.inspect_dir = cache.path().join("inspect");
        run(&snapshot, category).0
    }
}

/// What a pass spent on answers across files.
#[derive(Debug, PartialEq)]
struct Work {
    /// How many files each analysis of imports and exports covered.
    analyses: Vec<usize>,
    cycle_searches: usize,
    duplicate_groupings: usize,
}

fn run(snapshot: &InspectSnapshot, category: InspectCategory) -> (Value, Work) {
    CROSS_FILE_ANALYSES.take();
    cycles::GRAPHS_SEARCHED.set(0);
    duplicates::GROUPINGS.set(0);
    let answer = InspectManager::new()
        .tier2_run_with_reuse_result(snapshot.clone(), category, None)
        .outcome
        .unwrap()
        .aggregate;
    let work = Work {
        analyses: CROSS_FILE_ANALYSES.take(),
        cycle_searches: cycles::GRAPHS_SEARCHED.get(),
        duplicate_groupings: duplicates::GROUPINGS.get(),
    };
    (answer, work)
}

fn bytes(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap()
}

/// The work of a pass that scanned `scanned` files and answered once for the
/// project. Cycles stores resolved imports, so its scan analyzes the scanned
/// files too.
fn one_answer(category: InspectCategory, scanned: usize) -> Work {
    let of = |wanted| usize::from(category == wanted);
    Work {
        analyses: match category {
            InspectCategory::UnusedExports => vec![FILES],
            InspectCategory::Cycles => vec![scanned, FILES],
            _ => Vec::new(),
        },
        cycle_searches: of(InspectCategory::Cycles),
        duplicate_groupings: of(InspectCategory::Duplicates),
    }
}

#[test]
fn a_pass_works_the_project_answer_out_once() {
    for category in CATEGORIES {
        let project = Project::new();
        let (cold, work) = project.run(category);
        assert!(cold["count"].as_u64().unwrap() > 0, "{category}: {cold:#}");
        assert_eq!(work, one_answer(category, FILES), "{category}: cold");

        // The new file ends the import cycle, leaves `a` without an importer
        // and is a third copy: every answer changes, and each depends on files
        // that this pass does not scan again.
        project.write(
            "src/b.ts",
            match category {
                InspectCategory::Duplicates => COPIED,
                _ => "export const b = 1;\n",
            },
        );
        let (changed, work) = project.run(category);
        assert_ne!(changed, cold, "{category}");
        assert_eq!(work, one_answer(category, 1), "{category}: one changed");
        assert_eq!(
            bytes(&changed),
            bytes(&project.run_without_cache(category)),
            "{category}"
        );

        let (unchanged, work) = project.run(category);
        assert_eq!(bytes(&unchanged), bytes(&changed), "{category}");
        let none = Work {
            analyses: Vec::new(),
            cycle_searches: 0,
            duplicate_groupings: 0,
        };
        assert_eq!(work, none, "{category}: nothing changed");
    }
}

/// Every kind of file with a record of its own: analyzed, unparseable, not
/// text, generated, minified, over the size limit, in another language, and
/// linked from outside the project.
#[test]
fn a_facts_scan_stores_what_a_scan_with_an_answer_stores() {
    let outside = tempfile::tempdir().unwrap();
    for category in CATEGORIES {
        let project = Project::new();
        let root = project.snapshot.project_root.clone();
        let mut files = ["a", "b", "c", "d"]
            .map(|name| root.join(format!("src/{name}.ts")))
            .to_vec();
        files.extend([
            project.write("src/broken.ts", "export const = ;\nfunction {\n"),
            project.write("src/latin.ts", b"// \xff\n"),
            project.write("src/api.generated.ts", "export const api = 1;\n"),
            project.write("src/banner.ts", "// @generated\nexport const banner = 1;\n"),
            project.write("src/bundle.min.js", "export const min = 1;\n"),
            project.write(
                "src/large.ts",
                source_text::handwritten_graph_source_for_test(
                    5 * 1024 * 1024,
                    "export const large = 1;\n",
                ),
            ),
            project.write("src/lib.rs", "pub fn lib() -> u32 {\n    1\n}\n"),
            project.write("README.md", "# Notes\n"),
            project.write("LICENSE", "text\n"),
            root.join("src/gone.ts"),
        ]);
        #[cfg(unix)]
        if category != InspectCategory::Duplicates {
            let target = outside.path().join("app.ts");
            std::fs::write(&target, "export {};\n").unwrap();
            let link = root.join("src/link.ts");
            std::os::unix::fs::symlink(target, &link).unwrap();
            files.push(link);
        }
        #[cfg(not(unix))]
        let _ = &outside;

        let manager = InspectManager::new();
        let mut job = manager.tier2_reuse_job(project.snapshot.clone(), category, None);
        job.scope_files = files;
        let with_answer = {
            let oxc = manager
                .oxc_result_for_scan(&job, &job.scope_files, &[])
                .unwrap();
            manager
                .scan_with_file_progress(&job, oxc.as_ref())
                .outcome
                .unwrap()
        };
        let facts = {
            let oxc = manager
                .oxc_facts_for_scan(&job, &job.scope_files, &[])
                .unwrap();
            manager
                .scan_facts_with_file_progress(&job, oxc.as_ref())
                .outcome
                .unwrap()
        };

        assert!(with_answer.aggregate["count"].is_u64(), "{category}");
        assert_eq!(facts.aggregate, json!({}), "{category}");
        assert_eq!(facts.scanned_files, with_answer.scanned_files, "{category}");
        assert!(
            facts.contributions.len() >= job.scope_files.len() - 4,
            "{category}: {} of {} files have a record",
            facts.contributions.len(),
            job.scope_files.len()
        );
        assert_eq!(
            facts.contributions.len(),
            with_answer.contributions.len(),
            "{category}"
        );
        for (stored, expected) in facts.contributions.iter().zip(&with_answer.contributions) {
            assert_eq!(stored.file_path, expected.file_path, "{category}");
            let file = stored.file_path.display();
            assert_eq!(stored.freshness, expected.freshness, "{category}: {file}");
            assert_eq!(
                String::from_utf8(bytes(&stored.contribution)).unwrap(),
                String::from_utf8(bytes(&expected.contribution)).unwrap(),
                "{category}: {file}"
            );
            assert_eq!(stored.type_ref_names, expected.type_ref_names);
        }
        assert_eq!(
            bytes(&roll_up_tier2_contributions(&job, &facts.contributions)),
            bytes(&roll_up_tier2_contributions(
                &job,
                &with_answer.contributions
            )),
            "{category}"
        );
    }
}
