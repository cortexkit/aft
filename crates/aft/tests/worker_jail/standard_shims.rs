use super::{quote, Jail};

#[tokio::test]
#[ignore = "requires active bubblewrap; run in Linux sandbox acceptance"]
async fn standard_pinned_worker_keeps_refusing_shims_on_path() {
    let mut jail = Jail::start_with_profile(None, None, true, "standard", false).await;
    // The fixture sets AFT_CACHE_DIR; the legacy storage fallback appends aft.
    let shims = jail.data.join("cortexkit/aft/cache/aft/shims/worker");
    // Verify lookup and the installed refusal source without running either
    // command, even when a missing shim would fall through to the host binary.
    let reply = jail
        .bash(&format!(
            "dir={}; for shim in yes stress; do \
             expected=\"$dir/$shim\"; resolved=$(command -v \"$shim\") || resolved='<not found>'; \
             if test \"$resolved\" != \"$expected\"; then reason='unexpected PATH lookup'; \
             elif ! test -x \"$expected\"; then reason='not executable'; \
             elif ! grep -Fq 'is refused in worker shells' \"$expected\"; then reason='refusal text missing'; \
             else continue; fi; \
             mode=$(stat -Lc '%a' -- \"$expected\" 2>/dev/null) || mode='<unavailable>'; \
             printf 'Pinned shim %s: %s; command -v=%s; expected=%s; file mode=%s\\n' \
               \"$shim\" \"$reason\" \"$resolved\" \"$expected\" \"$mode\"; exit 7; \
             done; echo PINNED_SHIMS_$((1+1))",
            quote(&shims)
        ))
        .await;
    let report = jail.launch_reports();
    assert!(
        report.contains("profile=standard backend=bwrap"),
        "{report}"
    );
    assert!(reply.contains("PINNED_SHIMS_2"), "{reply}");
}
