#!/usr/bin/env python3
"""Add bare declaration lookups with answer paths verified on the pinned AFT tree."""

from __future__ import annotations

import json
from pathlib import Path

from search_quality_lib import canonical_json


def main() -> None:
    manifest_path = Path(__file__).with_name("real-query-manifest.json")
    manifest = json.loads(manifest_path.read_text())
    rows = manifest["rows"]
    fixtures = [
        (950001, "pub struct Failure", "crates/aft/src/compress/vitest.rs", "crates/aft/src",
         "compress/vitest.rs:10 defines `struct Failure` without a visibility modifier; refresh/mod.rs:145 declares `pub struct FailureTracker`, which contains the query verbatim but defines a different name."),
        (950002, "pub(crate) fn canonicalize_for_search_membership", "crates/aft/src/search_index.rs", None,
         "search_index.rs:5954 defines the function without a visibility modifier."),
        (950003, "export class BridgeError", "packages/pi-plugin/src/tools/_shared.ts", None,
         "_shared.ts:198 defines the exported BridgeError class."),
        (950004, "class AftProtocolError", "benchmarks/aft-search/run.py", None,
         "run.py:31 defines AftProtocolError as a subclass of RuntimeError."),
    ]
    ids = {f"followup-census:{number}" for number, *_ in fixtures}
    rows = [row for row in rows if row["episode_id"] not in ids]
    binding = next(row for row in rows if "embedding_pack" in row and "excluded_reason" not in row)
    for number, query, answer, path, basis in fixtures:
        rows.append({
            **{key: binding[key] for key in ("repo", "sha", "embedding_pack", "embedding_pack_sha256", "evidence_tree_sha256")},
            "episode_id": f"followup-census:{number}",
            "query": query,
            "opened_file": answer,
            "answer_kind": "definition",
            "answer_key_basis": basis,
            "row_source": "constructed from pinned AFT repository content; not telemetry",
            "include_tests": False,
            "include_tests_source": "default",
            "pinned_shape": "short",
            "mechanism": "identifier_not_definition_first",
            "census_stratum": "short",
            **({"path": path} if path else {}),
        })
    manifest["rows"] = rows
    manifest_path.write_bytes(canonical_json(manifest))
    print(f"declaration_rows:{len(fixtures)}")


if __name__ == "__main__":
    main()
