#[derive(Clone, Default)]
pub(super) struct RecordingWriter(pub(super) Arc<parking_lot::Mutex<Vec<(String, Bytes)>>>);
impl Writer for RecordingWriter {
    async fn put(&mut self, key: &str, value: Bytes) -> Result<(), &'static str> {
        self.0.lock().push((key.into(), value));
        Ok(())
    }
}

use super::*;
