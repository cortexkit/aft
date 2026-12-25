//! Edits to one Rust file's `use` lines, in every form a `use` can take,
//! each checked against a cold build of the edited checkout.

use super::{checkout, update_checked_bytes};
use crate::data_layer::callgraph::{CheckoutInputs, FileResolution};

const EDITED: &str = "src/model.rs";
const TRAIT_CALLER: &str = "src/caller.rs";
/// Files calling `get` on a receiver of unknown type: each lists every
/// declared `get`, so each reads the method names of [`EDITED`].
const READERS: [&str; 3] = ["src/r0.rs", "src/r1.rs", "src/r2.rs"];

fn input(uses: &str) -> CheckoutInputs {
    input_with_caller(uses, "use crate::api::Run;")
}

fn input_with_caller(uses: &str, caller_uses: &str) -> CheckoutInputs {
    let caller = format!(
        "{caller_uses}\nuse crate::model::Thing;\nfn call(thing: Thing) {{ thing.run(); }}\n"
    );
    let edited = format!(
        "{uses}\npub struct Thing;\nimpl Thing {{ pub fn get(&self) {{}} pub fn len(&self) {{}} }}\n\
         impl Run for Thing {{ fn run(&self) {{}} }}\n"
    );
    let api =
        "pub trait Run { fn run(&self); }\npub trait Walk { fn run(&self); }\npub struct Kit;\n\
               pub mod deep { pub struct Deep; pub struct More; }\n\
               #[macro_export] macro_rules! make { () => {}; }\n";
    let reader = "fn read(list: &[u8]) {\n    let one = list[0];\n    one.get();\n    \
                  list.iter().map(|each| each.get());\n    one.next().get();\n}\n";
    let mut files = vec![
        (
            "Cargo.toml",
            "[package]\nname = 'use_demo'\nversion = '0.1.0'\n",
        ),
        (
            "src/lib.rs",
            "pub mod api; pub mod other; pub mod model; mod caller; mod r0; mod r1; mod r2;\n",
        ),
        ("src/api.rs", api),
        ("src/other.rs", api),
        (EDITED, &edited),
        (TRAIT_CALLER, &caller),
    ];
    files.extend(READERS.map(|path| (path, reader)));
    checkout(&files, &[])
}

/// What the caller's `thing.run()` resolves to.
fn run_targets(caller: &FileResolution) -> Vec<(String, String)> {
    caller
        .sites
        .iter()
        .filter(|site| site.site.member.as_deref() == Some("run"))
        .flat_map(|site| &site.resolution.targets)
        .map(|target| (target.file.clone(), target.symbol.clone()))
        .collect()
}

/// A `use` that brings in nothing the file's methods or types name leaves
/// every file calling one of its method names alone.
#[test]
fn a_use_line_no_fact_names_resolves_only_its_own_file_again() {
    const RUN: &str = "use crate::api::Run;";
    for added in [
        "use std::time::Instant;",
        "use crate::api::Kit;",
        "use crate::api::Kit as Tool;",
        "use crate::api::Walk as _;",
        "use crate::api::deep::*;",
        "use crate::api::{Kit, deep::{Deep, More as Renamed}};",
        "use crate::api::{self, Kit};",
        "use crate::make;",
        "use crate::make as build;",
        "use crate::api::Walk;",
        "fn body() { use crate::api::Kit; }",
        "mod tests { use super::*; use crate::api::deep::Deep; }",
    ] {
        let with = format!("{RUN}\n{added}");
        for (before, after) in [(RUN, with.as_str()), (with.as_str(), RUN)] {
            let (stats, cold) = update_checked_bytes(input(before), input(after), &[EDITED]);
            assert!(
                READERS
                    .iter()
                    .all(|reader| !stats.touched.contains(*reader)),
                "{before:?} -> {after:?} resolved the readers of `get` again: {stats:?}"
            );
            assert_eq!(
                run_targets(&cold[TRAIT_CALLER]),
                [(EDITED.to_string(), "Run for Thing::run".to_string())],
                "{after:?}"
            );
            for reader in READERS {
                let read = &cold[reader].site_dependencies;
                assert!(
                    read.contains("u:rust\tget"),
                    "{reader} must read `get`: {read:?}"
                );
            }
        }
    }
}

/// A `use` that changes which trait the file implements changes what a call
/// in another, unedited file resolves to, in every form that can do so.
#[test]
fn a_use_line_that_moves_an_implemented_trait_reaches_its_callers() {
    for (hit, miss) in [
        ("use crate::api::Run;", "use crate::other::Run;"),
        (
            "use crate::api::Run as Run;",
            "use crate::other::Walk as Run;",
        ),
        ("use crate::api::*;", "use crate::other::*;"),
        (
            "use crate::api::{deep::Deep, Run};",
            "use crate::other::{deep::Deep, Run};",
        ),
        ("pub use crate::api::Run;", "pub use crate::other::Run;"),
        ("use crate::api::Run;", "use crate::api::Run as _;"),
        ("use crate::api::Run;", ""),
    ] {
        let mut answers = Vec::new();
        for (before, after) in [(miss, hit), (hit, miss)] {
            let (stats, cold) = update_checked_bytes(input(before), input(after), &[EDITED]);
            assert!(
                stats.touched.contains(TRAIT_CALLER),
                "{before:?} -> {after:?} left the caller alone: {stats:?}"
            );
            answers.push(run_targets(&cold[TRAIT_CALLER]));
        }
        assert_eq!(
            answers[0],
            [(EDITED.to_string(), "Run for Thing::run".to_string())],
            "{hit:?}"
        );
        assert!(answers[1].is_empty(), "{miss:?}: {:?}", answers[1]);
    }
}

/// A trait import in the calling file decides which method it may call.
#[test]
fn a_trait_import_edited_in_the_caller_matches_a_cold_build() {
    let with = |uses: &str| input_with_caller("use crate::api::Run;", uses);
    for (hit, miss) in [
        ("use crate::api::Run;", ""),
        ("use crate::api::{Kit, Run};", "use crate::api::Kit;"),
        ("use crate::api::Run;", "use crate::other::Run;"),
    ] {
        let (_, cold) = update_checked_bytes(with(hit), with(miss), &[TRAIT_CALLER]);
        assert!(run_targets(&cold[TRAIT_CALLER]).is_empty(), "{miss:?}");
        let (_, cold) = update_checked_bytes(with(miss), with(hit), &[TRAIT_CALLER]);
        assert_eq!(run_targets(&cold[TRAIT_CALLER]).len(), 1, "{hit:?}");
    }
}
