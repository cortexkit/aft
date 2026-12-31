use super::*;

/// A request that the service got, with the way back to who sent it.
pub(in crate::subc::settings) struct Question {
    pub(in crate::subc::settings) body: Value,
    corr: u64,
    replies: readiness::PendingControlReplies,
}

impl Question {
    pub(super) fn own(frame: &Frame, replies: readiness::PendingControlReplies) -> Self {
        Self {
            body: serde_json::from_slice(&frame.body).unwrap(),
            corr: frame.header.corr,
            replies,
        }
    }

    /// Returns whether somebody still waits, as far as the service can tell.
    pub(in crate::subc::settings) fn answer(&self, kind: FrameType, body: Value) -> bool {
        let body = serde_json::to_vec(&body).unwrap();
        let frame = Frame::build(kind, control_flags(), 0, 0, self.corr, body).unwrap();
        self.replies.resolve(frame)
    }
}
