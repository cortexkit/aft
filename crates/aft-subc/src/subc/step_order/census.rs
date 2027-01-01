use super::*;
use crate::memory::MemoryEstimate;
use crate::subc::memory_owners::CensusInstances;

pub(super) static INSTANCES: CensusInstances<StepOrder> = CensusInstances::new();

pub(in crate::subc) fn retained_memory() -> MemoryEstimate {
    INSTANCES.measure(measure)
}

fn measure(order: &StepOrder) -> MemoryEstimate {
    order.registry.try_lock().map_or_else(
        |_| MemoryEstimate::busy(),
        |registry| registry_memory(&registry),
    )
}

fn slots<K, V>(map: &HashMap<K, V>) -> usize {
    map.capacity() * size_of::<(K, V)>()
}

pub(super) fn registry_memory(r: &Registry) -> MemoryEstimate {
    let frame_bytes = r
        .waiters
        .values()
        .map(|waiter| waiter.frame.frame.body.capacity())
        .chain(
            r.checks
                .values()
                .map(|check| check.frame.frame.body.capacity()),
        )
        .chain(
            r.replays
                .iter()
                .map(|claim| claim.request.frame.body.capacity()),
        )
        .sum::<usize>();
    let bytes = slots(&r.steps)
        + slots(&r.recent)
        + slots(&r.calls)
        + r.closed_shells.capacity() * size_of::<Request>()
        + slots(&r.unrecorded)
        + slots(&r.waiters)
        + slots(&r.personal_readers)
        + slots(&r.writers)
        + slots(&r.checks)
        + slots(&r.withdrawing)
        + slots(&r.overtaken)
        + r.replays.capacity() * size_of::<Withdrawal>()
        + frame_bytes
        + r.steps
            .values()
            .map(|step| slots(&step.active) + step.settled.len() * size_of::<u32>())
            .sum::<usize>()
        + r.recent
            .values()
            .map(|recent| recent.settled.len() * size_of::<u32>())
            .sum::<usize>()
        + r.waiters
            .values()
            .map(|waiter| {
                waiter.earlier.capacity() * size_of::<u32>()
                    + waiter.log.as_ref().map_or(0, WaitLog::retained_bytes)
            })
            .sum::<usize>()
        + r.calls
            .values()
            .filter_map(|call| call.personal_reader.as_ref())
            .map(PersonalReader::retained_bytes)
            .sum::<usize>()
        + r.personal_readers
            .values()
            .map(WaitingPersonalReader::retained_bytes)
            .sum::<usize>()
        + r.withdrawing
            .values()
            .map(|charges| charges.capacity() * size_of::<WaitCharge>())
            .sum::<usize>();
    MemoryEstimate::partial(bytes as u64)
        .count("steps", r.steps.len())
        .count("recent", r.recent.len())
        .count("calls", r.calls.len())
        .count("unrecorded", r.unrecorded.len())
        .count("waiters", r.waiters.len() + r.personal_readers.len())
        .count("writers", r.writers.len())
        .count("checks", r.checks.len())
        .count("replays", r.replays.len())
        .count("withdrawing", r.withdrawing.len())
        .count("frame_buffer_bytes", frame_bytes)
        .gap("nested_keys_decoded_arguments_and_ledger_results")
        .gap("shared_shell_observation_allocations")
        .gap("container_bookkeeping")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_census_step_history_grows_and_skips_a_held_lock() {
        let order = StepOrder::tracked();
        let mut registry = order.registry.lock().unwrap();
        assert_eq!(measure(&order).status, "busy");
        let mut census = serde_json::json!({
            "process": {},
            "owners": {"complete": false, "not_estimated": [], "skipped": []},
        });
        crate::subc::memory_owners::append_route_owners(&mut census);
        let owners = &census["owners"];
        let listed = ["step_order", "route_order", "tool_schemas"]
            .map(|name| owners[name]["estimated_bytes"].as_u64().unwrap_or(0));
        assert_eq!(
            census["process"]["owners_attributed_bytes"],
            listed.iter().sum::<u64>()
        );
        assert!(owners["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "step_order"));
        assert!(owners["step_order"]["instances_skipped"].as_u64().unwrap() >= 1);
        let key = StepKey(
            SessionKey {
                principal: "carrier".into(),
                harness: "harness".into(),
                session: "session".into(),
            },
            "step".into(),
        );
        registry.steps.insert(
            key.clone(),
            Step {
                active: HashMap::new(),
                settled: BTreeSet::from([1]),
                touched: Instant::now(),
            },
        );
        registry.recent.insert(
            key,
            Recent {
                settled: BTreeSet::from([2]),
                touched: Instant::now(),
            },
        );
        drop(registry);
        let populated = measure(&order);
        assert_eq!(populated.counts["steps"], 1);
        assert_eq!(populated.counts["recent"], 1);
        *order.registry.lock().unwrap() = Registry::default();
        let empty = measure(&order);
        assert_eq!(empty.counts["steps"], 0);
        assert_eq!(empty.counts["recent"], 0);
        assert!(empty.estimated_bytes < populated.estimated_bytes);
    }
}
