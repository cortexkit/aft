use super::*;
pub(in crate::subc) use cortexkit_role_tool_provider::withdraw::withdraw_reasons::PERSON_STOPPED;

const CAPABILITY: &str = "withdraw-person-stopped/v1";

pub(super) fn advertised(entries: &[subc_client_rs::CatalogEntry]) -> bool {
    entries.iter().any(|entry| {
        entry.module_id == CINGULATE_MODULE_ID
            && aft_base::protocol::catalog_presence::advertises(entry, CAPABILITY)
    })
}

pub(in crate::subc) async fn params(
    transport: &dyn ConsentTransport,
    id: &str,
    person_stopped: bool,
    timeout: Duration,
) -> Value {
    // Older Approvals reject the entire withdrawal if the reason is present.
    if person_stopped && transport.supports_person_stopped(timeout).await {
        json!({"elicitation_id": id, "reason": PERSON_STOPPED})
    } else {
        json!({"elicitation_id": id})
    }
}

pub(in crate::subc) fn note_waiter(executor: &Arc<Executor>, route: RouteChannel, corr: u64) {
    let flights = SETTLEMENT_FLIGHTS.lock().unwrap();
    for flight in flights.iter().filter_map(std::sync::Weak::upgrade) {
        if flight.route == route
            && flight.corr == corr
            && flight.executor.ptr_eq(&Arc::downgrade(executor))
        {
            flight.person_stopped.store(true, Ordering::Release);
        }
    }
}

pub(in crate::subc) fn ignore_unknown_reason(body: &mut Value) {
    if let Some(arguments) = body.get_mut("arguments").and_then(Value::as_object_mut) {
        if arguments.get("reason").and_then(Value::as_str) != Some(PERSON_STOPPED) {
            arguments.remove("reason");
        }
    }
}

pub(super) fn waiting_elsewhere(flight: &SettlementFlight) -> bool {
    flight.person_stopped.load(Ordering::Acquire)
        && SETTLEMENT_FLIGHTS
            .lock()
            .unwrap()
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .any(|other| {
                Arc::ptr_eq(&other.group, &flight.group)
                    && !other.person_stopped.load(Ordering::Acquire)
            })
}
