//! Route push queues, replay limits, and background subscription bookkeeping.

use super::*;

/// Per-session in-memory replay cap for must-deliver Push frames. This covers
/// detach/re-attach while AFT stays alive; unacked registry tasks recover across restarts.
pub(super) const PUSH_BUFFER_MAX_PER_KEY: usize = 256;

pub(super) const RELIABLE_WRITER_RETRY_INITIAL_BACKOFF: Duration = Duration::from_millis(10);
pub(super) const RELIABLE_WRITER_RETRY_MAX_BACKOFF: Duration = Duration::from_millis(250);

/// Small bounded memory of completed task ids used to suppress stale lossy
/// long-running reminders that arrive after their reliable completion event.
pub(super) const COMPLETED_TASK_SUPPRESSION_MAX: usize = 4096;

pub(super) type PushEnvelope = (ProjectRootId, PushFrame);
pub type LossyPushEnvelope = (u64, ProjectRootId, PushFrame);
pub type RetryBuffer = HashMap<RouteChannel, VecDeque<(push::ReplayKey, PushFrame)>>;

#[derive(Clone)]
pub struct PushSenders {
    pub(super) lossy_tx: mpsc::Sender<LossyPushEnvelope>,
    pub(super) reliable_tx: push::ReliableIngress,
    pub(super) lossy_overflow: Arc<push::LossyOverflow>,
    pub(super) lossy_seq: Arc<AtomicU64>,
    pub(super) fleet_status_client: FleetStatusClient,
}

#[cfg(feature = "test-hooks")]
impl PushSenders {
    pub fn new_for_test(
        lossy_tx: mpsc::Sender<LossyPushEnvelope>,
        reliable_tx: push::ReliableIngress,
    ) -> Self {
        Self {
            lossy_tx,
            reliable_tx,
            lossy_overflow: Arc::default(),
            lossy_seq: Arc::new(AtomicU64::new(0)),
            fleet_status_client: FleetStatusClient::channel(1).0,
        }
    }
}

#[derive(Clone)]
pub struct BgSub {
    pub corr: u64,
    pub ver: u8,
    pub flags: Flags,
    pub root: ProjectRootId,
    pub session: String,
}

pub(super) fn insert_bg_subscription_index(
    bg_sub_by_session: &mut BgSubsBySession,
    root: ProjectRootId,
    session: crate::bash_background::TaskIdentity,
    channel: RouteChannel,
) {
    bg_sub_by_session
        .entry((root, session))
        .or_default()
        .insert(channel);
}

pub(super) fn remove_bg_subscription_index(
    bg_sub_by_session: &mut BgSubsBySession,
    channel: RouteChannel,
    identity: Option<&RouteIdentity>,
) {
    if let Some(identity) = identity {
        let key = (identity.root.clone(), identity.task_identity());
        let remove_key = bg_sub_by_session.get_mut(&key).is_some_and(|channels| {
            channels.remove(&channel);
            channels.is_empty()
        });
        if remove_key {
            bg_sub_by_session.remove(&key);
        }
    } else {
        bg_sub_by_session.retain(|_, channels| {
            channels.remove(&channel);
            !channels.is_empty()
        });
    }
}

pub(super) async fn end_bg_subscription(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    bg_subs: &mut HashMap<RouteChannel, BgSub>,
    bg_sub_by_session: &mut BgSubsBySession,
    bg_wake_pending: &mut BgWakePending,
    channel: RouteChannel,
    identity: Option<&RouteIdentity>,
    cause: &str,
) -> Result<(), SubcError> {
    if let Some(sub) = bg_subs.remove(&channel) {
        bg_wake_pending.remove(&channel);
        remove_bg_subscription_index(bg_sub_by_session, channel, identity);
        metrics.record_bg_subscription_ended(&sub.root, &sub.session, channel, cause);
        push::send_reliable_bg_stream_end(writer_tx, metrics, channel, &sub).await?;
    }
    Ok(())
}

/// Ends every held bg_events subscription with a clean StreamEnd when the daemon
/// starts draining this module.
///
/// A held subscription is an open request as far as the daemon is concerned, so
/// while any is open the drain can never reach request quiescence and always
/// runs to its forced-teardown ceiling. Tool calls in flight are untouched and
/// finish normally. The stream carries only wake nudges; completions stay in the
/// per-session registry until acked, and the bridge's subscription reopens on
/// StreamEnd and drains that registry, so nothing queued is lost.
pub(super) async fn end_bg_subscriptions_for_drain(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    bg_subs: &mut HashMap<RouteChannel, BgSub>,
    bg_sub_by_session: &mut BgSubsBySession,
    bg_wake_pending: &mut BgWakePending,
    routes: &HashMap<RouteChannel, RouteIdentity>,
) -> Result<usize, SubcError> {
    let channels: Vec<RouteChannel> = bg_subs.keys().copied().collect();
    for &channel in &channels {
        end_bg_subscription(
            writer_tx,
            metrics,
            bg_subs,
            bg_sub_by_session,
            bg_wake_pending,
            channel,
            routes.get(&channel),
            "module-draining",
        )
        .await?;
    }
    Ok(channels.len())
}
