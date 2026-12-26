/// The health reply travels on the control channel and must stay cheap, so the
/// code that builds it may not open the hashline edit stores.
#[test]
fn channel0_health_source_does_not_mention_hashline_stores() {
    let mentions_hashline = include_str!("../../../../../src/subc/health.rs")
        .lines()
        .map(str::trim_start)
        .filter(|line| !line.starts_with("//") && !line.starts_with('*'))
        .any(|line| line.contains("hashline"));
    assert!(!mentions_hashline);
}
