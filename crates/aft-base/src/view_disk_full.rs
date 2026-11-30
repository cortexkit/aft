use serde::Serialize;

pub(crate) const CODE: &str = "disk_full";

pub const MESSAGE: &str = "Index storage is paused: the disk is full. AFT keeps serving the last complete index, if one exists, and tries again when more space frees up, or after a wait. The index may not include the newest changes.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiskFullCondition {
    pub code: &'static str,
    pub message: String,
}

impl DiskFullCondition {
    pub fn observed(error: &str) -> Option<Self> {
        is_message(error).then(|| Self {
            code: CODE,
            message: MESSAGE.to_string(),
        })
    }
}

pub fn is_message(message: &str) -> bool {
    message == MESSAGE
}
