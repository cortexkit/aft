use super::*;

fn legacy_maintenance_pass(
    roots: &mut HashMap<ProjectRootId, RootMeta>,
    budget: usize,
    binds: &HashSet<ProjectRootId>,
    limits: ConfigureTailLimits,
) -> (Vec<(ProjectRootId, MaintenanceDrainKind)>, bool) {
    let tails_in_flight = roots
        .values()
        .filter(|meta| meta.configure_tail_in_flight)
        .count();
    let mut order = roots.keys().cloned().collect::<Vec<_>>();
    order.sort_by(|left, right| {
        let last = |root| {
            roots
                .get(root)
                .and_then(|meta| meta.maintenance_last_submitted)
        };
        last(left)
            .cmp(&last(right))
            .then_with(|| left.as_path().cmp(right.as_path()))
    });
    admit_maintenance_jobs(
        order,
        roots,
        None,
        &HashMap::new(),
        &BgWakePending::new(),
        budget,
        binds,
        limits,
        tails_in_flight,
    )
}

fn current_maintenance_pass(
    roots: &mut HashMap<ProjectRootId, RootMeta>,
    budget: usize,
    binds: &HashSet<ProjectRootId>,
    limits: ConfigureTailLimits,
) -> (Vec<(ProjectRootId, MaintenanceDrainKind)>, bool) {
    due_maintenance_jobs_with_tail_limits(
        roots,
        None,
        &HashMap::new(),
        &BgWakePending::new(),
        budget,
        binds,
        limits,
    )
}

fn checkouts(dir: &std::path::Path, count: usize) -> Vec<ProjectRootId> {
    (0..count)
        .map(|i| {
            let path = dir.join(format!("checkout-{i:04}"));
            std::fs::create_dir(&path).unwrap();
            ProjectRootId::from_path(&path).unwrap()
        })
        .collect()
}

#[test]
fn maintenance_order_and_deferrals_match_the_legacy_pass() {
    let dir = tempfile::tempdir().unwrap();
    let checkouts = checkouts(dir.path(), 25);
    let now = Instant::now();
    let mut seed = 0xc49b_0851u64;
    let mut random = |limit| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 32) % limit
    };

    for _ in 0..250 {
        let mut current = HashMap::new();
        let mut legacy = HashMap::new();
        let mut binds = HashSet::new();
        for root in &checkouts {
            let last = match random(4) {
                0 => None,
                age => Some(now + std::time::Duration::from_secs(age)),
            };
            let poisoned = random(8) == 0;
            let quiesced = random(3) == 0;
            let tails = random(4) == 0;
            let queued = random(4) == 0;
            if random(5) == 0 {
                binds.insert(root.clone());
            }
            for states in [&mut current, &mut legacy] {
                let mut meta = RootMeta::new(now);
                meta.maintenance_last_submitted = last;
                meta.maintenance_poisoned = poisoned;
                meta.unbound_quiesced = quiesced;
                meta.configure_tail_in_flight = tails;
                meta.maintenance_jobs_in_flight = usize::from(tails);
                meta.maintenance_pending = tails || queued;
                if queued {
                    meta.maintenance_queued_kinds
                        .push_back(MaintenanceDrainKind::Watcher);
                    if !tails {
                        meta.maintenance_queued_kinds
                            .push_back(MaintenanceDrainKind::ConfigureTail);
                    }
                }
                states.insert(root.clone(), meta);
            }
        }
        let budget = random(20) as usize;
        let limits = ConfigureTailLimits {
            concurrency: random(15) as usize,
            admissions_per_tick: random(5) as usize,
        };
        assert_eq!(
            current_maintenance_pass(&mut current, budget, &binds, limits),
            legacy_maintenance_pass(&mut legacy, budget, &binds, limits)
        );
        for root in &checkouts {
            let a = &current[root];
            let b = &legacy[root];
            assert_eq!(a.maintenance_queued_kinds, b.maintenance_queued_kinds);
            assert_eq!(a.maintenance_jobs_in_flight, b.maintenance_jobs_in_flight);
            assert_eq!(a.maintenance_pending, b.maintenance_pending);
            assert_eq!(a.configure_tail_in_flight, b.configure_tail_in_flight);
        }
    }
}

#[test]
fn maintenance_idle_pass_timings() {
    if std::env::var_os("AFT_MEASURE_IDLE_DISPATCH").is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let checkouts = checkouts(dir.path(), 2000);
    let now = Instant::now();
    let binds = HashSet::new();
    let limits = ConfigureTailLimits::PRODUCTION;
    for idle in [10, 500, 2000] {
        let mut roots = checkouts[..idle]
            .iter()
            .map(|root| {
                let mut meta = RootMeta::new(now);
                // No executor in this fixture: model retained, quiesced roots so
                // no jobs are due and the timing isolates maintenance selection.
                meta.unbound_quiesced = true;
                (root.clone(), meta)
            })
            .collect();
        for (label, legacy) in [("before", true), ("after", false)] {
            let iterations = 200;
            let start = Instant::now();
            for _ in 0..iterations {
                let result = if legacy {
                    legacy_maintenance_pass(&mut roots, MAINTENANCE_SUBMIT_BUDGET, &binds, limits)
                } else {
                    current_maintenance_pass(&mut roots, MAINTENANCE_SUBMIT_BUDGET, &binds, limits)
                };
                assert_eq!(result, (Vec::new(), false));
            }
            println!(
                "maintenance: {idle} idle, {label}, {:.0} ns/pass",
                start.elapsed().as_nanos() as f64 / f64::from(iterations)
            );
        }
    }
}
