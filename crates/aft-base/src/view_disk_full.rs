use serde::Serialize;

pub(crate) const CODE: &str = "disk_full";

pub const MESSAGE: &str = "Index storage is paused: {free} is free on this disk and AFT keeps {floor} free. Unused index data is being cleaned up; retry later.";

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
