use super::*;

pub(super) struct BatchFilter<'a> {
    pub(super) keys: &'a HashSet<ServerKey>,
    pub(super) include_unmatched: bool,
    pub(super) pass_files: &'a mut HashSet<PathBuf>,
}

#[derive(Default)]
pub(super) struct ScopedBatchCoverage {
    pub(super) eligible: HashSet<PathBuf>,
    pub(super) not_examined: HashSet<PathBuf>,
}

#[derive(Default)]
pub(super) struct CollectedBatch {
    pub(super) collection: DiagnosticsCollection,
    pub(super) scope_files: Option<usize>,
    pub(super) coverage: Option<ScopedBatchCoverage>,
}

impl CollectedBatch {
    pub(super) fn into_outcome(self, snapshot: &InspectSnapshot) -> JobOutcome {
        let authoritative = self.coverage.as_ref().map(|coverage| {
            let uncovered = self
                .collection
                .scope_coverage_gaps
                .iter()
                .map(|gap| &gap.file)
                .collect::<HashSet<_>>();
            coverage
                .eligible
                .iter()
                .filter(|file| !uncovered.contains(file))
                .count()
        });
        let mut payload = self.collection.into_payload(snapshot);
        if let Some(files) = self.scope_files {
            payload["scope_files"] = files.into();
        }
        if let Some(coverage) = self.coverage {
            payload["coverage"] = serde_json::json!({
                "files": coverage.eligible.len(),
                "examined": coverage.eligible.len() - coverage.not_examined.len(),
                "authoritative": authoritative,
                "not_examined": coverage.not_examined.len(),
                "file_cap": SCOPED_SWEEP_FILE_CAP,
            });
        }
        JobOutcome::Fresh { payload }
    }

    fn append(&mut self, other: Self) {
        self.scope_files = self.scope_files.or(other.scope_files);
        if let Some(coverage) = other.coverage {
            let combined = self.coverage.get_or_insert_with(Default::default);
            combined.eligible.extend(coverage.eligible);
            combined.not_examined.extend(coverage.not_examined);
        }
        let a = &mut self.collection;
        let b = other.collection;
        a.cargo_disabled_producers
            .extend(b.cargo_disabled_producers);
        a.uncertified_compiler_reports
            .extend(b.uncertified_compiler_reports);
        a.diagnostics.extend(b.diagnostics);
        a.producer_reports.extend(b.producer_reports);
        a.saved_compiler_reports.extend(b.saved_compiler_reports);
        a.server_ran |= b.server_ran;
        a.servers_pending.extend(b.servers_pending);
        a.producer_failures.extend(b.producer_failures);
        a.producer_failures_by_key
            .extend(b.producer_failures_by_key);
        a.producer_failure_files.extend(b.producer_failure_files);
        a.producer_notes.extend(b.producer_notes);
        a.producer_authority.extend(b.producer_authority);
        a.not_applicable.extend(b.not_applicable);
        a.scope_coverage_gaps.extend(b.scope_coverage_gaps);
        a.scope_walk_truncated |= b.scope_walk_truncated;
        a.authoritative_empty_producers
            .extend(b.authoritative_empty_producers);
        a.indexing_gaps.extend(b.indexing_gaps);
        a.checking_producers.extend(b.checking_producers);
        for (file, keys) in b.saved_files {
            a.saved_files.entry(file).or_default().extend(keys);
        }
        a.checking_reasons.extend(b.checking_reasons);
    }
}

/// Request-owned evidence, independent of the lifetime of the LSP clients.
/// Keep typed rows until the final render so overlapping producers count once.
#[derive(Default)]
pub struct InspectDiagnosticBatches {
    collected: CollectedBatch,
    pass_files: HashSet<PathBuf>,
}

impl InspectDiagnosticBatches {
    pub fn collect(
        &mut self,
        ctx: &dyn DiagnosticsHost,
        snapshot: &InspectSnapshot,
        scope: &JobScope,
        scope_candidates: Option<&ScopedCoverageCandidates>,
        producer_failures: &[ApplicableServerFailure],
        not_applicable: &[NotApplicableServer],
        expected_producers: &[ServerKey],
        producer_wait_gaps: &[(ServerKey, InspectProducerWaitGap)],
        sweep_deadline: Instant,
        rust_checks: Vec<InspectRustCheck>,
        include_unmatched: bool,
        include_tests: bool,
    ) -> Result<(), JobOutcome> {
        let keys = expected_producers
            .iter()
            .chain(producer_failures.iter().map(|failure| &failure.server_key))
            .cloned()
            .collect();
        let batch = collect_diagnostics_category(
            ctx,
            snapshot,
            scope,
            scope_candidates.is_some(),
            scope_candidates,
            false,
            producer_failures,
            not_applicable,
            expected_producers,
            producer_wait_gaps,
            Some(sweep_deadline),
            rust_checks,
            include_tests,
            Some(BatchFilter {
                keys: &keys,
                include_unmatched,
                pass_files: &mut self.pass_files,
            }),
        )?;
        self.collected.append(batch);
        Ok(())
    }

    pub fn finish(self, snapshot: &InspectSnapshot) -> JobOutcome {
        self.collected.into_outcome(snapshot)
    }
}
