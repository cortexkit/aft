use std::path::{Path, PathBuf};

use aft_store::family::InspectFacts;
use aft_store::ids::{ContentKey, Digest128};
use serde_json::Value;

use crate::cache_freshness::{self, FileFreshness};
use crate::inspect::cache::{expected_facts_version, TIER2_CONTRIBUTION_CACHE_VERSION};
use crate::inspect::job::{
    dead_code_skipped_language, FileContribution, InspectCategory, InspectJob,
};
use crate::inspect::scanners::{complexity, source_text};
use crate::parser::{detect_language, LangId};

// Bump when the family payload or its rebinding rules change independently
// of the checkout contribution format.
const FAMILY_FACTS_VERSION: u32 = 1;

pub(super) fn reuse(
    store: &InspectFacts,
    job: &InspectJob,
    scan_files: &mut Vec<PathBuf>,
    reused: &mut Vec<FileContribution>,
) {
    if !store.exists() {
        return;
    }
    scan_files.retain(|file| {
        if crate::executor::current_job_cancelled() {
            return true;
        }
        let Some(contribution) = load(store, job, file) else {
            return true;
        };
        reused.push(contribution);
        false
    });
}

fn load(store: &InspectFacts, job: &InspectJob, file: &Path) -> Option<FileContribution> {
    let metadata = std::fs::symlink_metadata(file).ok()?;
    let limit = match job.category {
        InspectCategory::Duplicates | InspectCategory::Complexity => source_text::MAX_SOURCE_BYTES,
        _ => source_text::MAX_GRAPH_SOURCE_BYTES,
    };
    if !metadata.is_file() || metadata.len() > limit {
        return None;
    }
    let relative = relative_file(job, file)?;
    let variant = variant(job, file)?;
    // Hash this checkout's file rather than trusting a sibling or a not-yet-
    // refreshed index view. The normal census still brackets the result.
    let freshness = cache_freshness::collect(file).ok()?;
    let content = content_key(freshness)?;
    let bytes = store.get(content, variant)?;
    let mut payload: Value = serde_json::from_slice(&bytes).ok()?;
    payload
        .as_object_mut()?
        .insert("file".into(), relative.clone().into());
    for field in ["parse_errors", "skipped_files"] {
        if let Some(items) = payload.get_mut(field).and_then(Value::as_array_mut) {
            for item in items {
                item.as_object_mut()?
                    .insert("file".into(), relative.clone().into());
            }
        }
    }
    Some(FileContribution::new(
        job.category,
        file,
        freshness,
        payload,
    ))
}

pub(super) fn remember(store: &InspectFacts, job: &InspectJob, contributions: &[FileContribution]) {
    for contribution in contributions {
        if crate::executor::current_job_cancelled() {
            break;
        }
        if let Some((content, variant, record)) = portable_record(job, contribution) {
            let _ = store.put(content, variant, &record);
        }
    }
}

fn portable_record(
    job: &InspectJob,
    contribution: &FileContribution,
) -> Option<(ContentKey, Digest128, Vec<u8>)> {
    let file = &contribution.file_path;
    let content = content_key(contribution.freshness)?;
    relative_file(job, file)?;
    let variant = variant(job, file)?;
    let mut payload = contribution.contribution.clone();
    let object = payload.as_object_mut()?;
    let own_file = object.remove("file")?;
    let oxc = object.get("oxc_facts");
    if let Some(facts) = oxc {
        // Some scanners also hash during contribution assembly. Do not store
        // old parser output under the hash of a newer buffer.
        if facts.get("content_hash")?.as_str()?
            != contribution.freshness.content_hash.to_hex().as_str()
        {
            return None;
        }
    }
    match job.category {
        InspectCategory::DeadCode => {
            // Checkout-relative Rust/Go module facts and graph-derived
            // fallback exports are not portable. The index store already
            // shares their underlying syntax records by content.
            if oxc.is_none() && !object.contains_key("skipped_languages") {
                return None;
            }
        }
        InspectCategory::UnusedExports => {
            if oxc.is_none()
                && (object.contains_key("parse_errors")
                    || !object.get("exports")?.as_array()?.is_empty()
                    || !object.get("imports")?.as_array()?.is_empty())
            {
                return None;
            }
        }
        InspectCategory::Cycles => {
            oxc?;
            // Resolve import edges against the receiving checkout's corpus
            // during rollup, not against the scan that produced these facts.
            object.insert("edges".into(), Value::Array(Vec::new()));
        }
        InspectCategory::Complexity => {
            if object
                .get("parse_error")
                .is_some_and(|error| error != "tree-sitter parse contains syntax errors")
            {
                return None;
            }
        }
        InspectCategory::Duplicates => {
            if object.contains_key("skipped_reason") {
                return None;
            }
        }
        _ => return None,
    }
    // A scanner may put batch-wide errors or skips on each contribution.
    // Only the owning file may carry them across checkouts.
    for field in ["parse_errors", "skipped_files"] {
        if let Some(items) = object.get_mut(field).and_then(Value::as_array_mut) {
            items.retain_mut(|item| {
                item.as_object_mut()
                    .and_then(|item| item.remove("file"))
                    .as_ref()
                    == Some(&own_file)
            });
            if items.is_empty() {
                object.remove(field);
            }
        }
    }
    Some((content, variant, serde_json::to_vec(&payload).ok()?))
}

fn content_key(freshness: FileFreshness) -> Option<ContentKey> {
    (freshness.content_hash != cache_freshness::zero_hash())
        .then(|| ContentKey::from_digest(Digest128::from_hash(&freshness.content_hash)))
}

fn relative_file(job: &InspectJob, path: &Path) -> Option<String> {
    Some(
        path.strip_prefix(&job.project_root)
            .ok()?
            .to_str()?
            .replace('\\', "/"),
    )
}

fn variant(job: &InspectJob, file: &Path) -> Option<Digest128> {
    let lang = detect_language(file);
    let graph = matches!(
        job.category,
        InspectCategory::Cycles | InspectCategory::DeadCode | InspectCategory::UnusedExports
    );
    let js = matches!(
        lang,
        Some(LangId::JavaScript | LangId::TypeScript | LangId::Tsx)
    );
    let dead_code_skip = (job.category == InspectCategory::DeadCode && !js)
        .then(|| dead_code_skipped_language(file))
        .flatten();
    if (job.category == InspectCategory::Cycles && !js)
        || (job.category == InspectCategory::DeadCode && !js && dead_code_skip.is_none())
        || (job.category == InspectCategory::Complexity && !complexity::analyzable(file))
        || (graph && js && source_text::graph_source_excluded(&job.project_root, file))
    {
        return None;
    }
    let parse_mode = (graph && js).then(|| crate::inspect::oxc_engine::path_parse_mode(file));
    let generated = crate::inspect::generated::relative_shape_is_generated(&job.project_root, file);
    // Resolver settings, entry points, and expected mirrors belong to
    // rollup, not to the facts. Parser mode and path classification are the
    // only non-content inputs to the portable payloads.
    let inputs = format!(
        "{FAMILY_FACTS_VERSION}:{TIER2_CONTRIBUTION_CACHE_VERSION}:{}:{}:{lang:?}:{dead_code_skip:?}:{parse_mode:?}:{generated}:{:?}",
        job.category, expected_facts_version(job.category), file.extension(),
    );
    Some(Digest128::of(inputs.as_bytes()))
}
