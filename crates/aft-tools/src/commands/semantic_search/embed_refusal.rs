use crate::synapse_embed::PauseCause;

pub(super) fn fallback_detail(cause: PauseCause) -> &'static str {
    match cause {
        PauseCause::LanePaused => "Semantic search unavailable: the embedding model is paused; using keyword search only.",
        PauseCause::OnBattery => aft_base::semantic_status::BATTERY_PAUSE_LINE,
        PauseCause::DeviceMemoryExhausted => "Semantic search unavailable: the graphics card has no memory left for the embedding model; using keyword search only. It works again when another program, such as a game, frees memory.",
        PauseCause::Transient | PauseCause::WarmingUp => "Semantic search unavailable: the embedding model can't answer at the moment; using keyword search only.",
    }
}
