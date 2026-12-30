use super::{Session, Sessions};
use crate::local_secret::output_reader::{self, Control, ReaderStatus};
use std::fs::File;
use std::io;
use std::sync::{Arc, Mutex};
use zeroize::Zeroizing;

#[derive(Default)]
pub(super) struct SessionReaders {
    masks: Vec<(String, Zeroizing<Vec<u8>>)>,
    readers: Vec<LiveReader>,
}

struct LiveReader {
    control: Arc<Mutex<Control>>,
    probe: File,
}

impl LiveReader {
    fn alive(&self) -> bool {
        // A probe error is not proof of exit. Require an acknowledgment.
        !matches!(
            output_reader::status(&self.probe),
            Ok(ReaderStatus::Complete { .. }
                | ReaderStatus::Expired { .. }
                | ReaderStatus::Failed { .. })
        )
    }
}

impl SessionReaders {
    pub(super) fn register(&mut self, id: &str, value: &[u8]) -> io::Result<()> {
        self.readers.retain(LiveReader::alive);
        for reader in &mut self.readers {
            if let Err(error) = reader.control.lock().unwrap().install(id, value) {
                if reader.alive() {
                    return Err(error);
                }
            }
        }
        self.masks
            .push((id.to_owned(), Zeroizing::new(value.to_vec())));
        Ok(())
    }

    pub(super) fn clear(&mut self) {
        self.readers.clear();
        self.masks.clear();
    }
}

pub(crate) struct LaunchMasks<'a>(&'a mut Session);

/// Own the child through scope placement so its PID cannot be reused while
/// the manager is being asked to move it. Waiting never stops the reader.
pub(crate) struct ReaderProcess {
    child: Option<std::process::Child>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    control: Arc<Mutex<Control>>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl ReaderProcess {
    pub(crate) fn id(&self) -> u32 {
        self.child.as_ref().expect("owned reader").id()
    }

    pub(crate) fn install_handover(
        &self,
        setup: output_reader::handover::Bootstrap<'_>,
    ) -> io::Result<output_reader::handover::Lease> {
        self.control.lock().unwrap().install_handover(setup)
    }
}

impl Drop for ReaderProcess {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = std::thread::Builder::new()
                .name("aft-output-reap".into())
                .spawn(move || {
                    let _ = child.wait();
                });
        }
    }
}

impl Sessions {
    /// Keep a first password's registration and a command's launch ordered.
    /// Even an unmasked launch keeps the session lock until it has spawned.
    pub(crate) fn with_launch_masks<T>(
        &self,
        session_id: &str,
        launch: impl FnOnce(LaunchMasks<'_>) -> T,
    ) -> T {
        let session = self.session(session_id);
        let mut owner = session.lock().unwrap();
        launch(LaunchMasks(&mut owner))
    }
}

impl LaunchMasks<'_> {
    pub(crate) fn has_mask(&self) -> bool {
        !self.0.ended && !self.0.detached.masks.is_empty()
    }

    pub(crate) fn capture(
        &mut self,
        outputs: [File; 2],
        lock: File,
        probe: File,
    ) -> io::Result<([File; 2], ReaderProcess)> {
        let mut reader = output_reader::spawn(outputs, lock)?;
        for (id, value) in &self.0.detached.masks {
            if let Err(error) = reader.control.install(id, value) {
                let _ = reader.child.kill();
                let _ = reader.child.wait();
                return Err(error);
            }
        }
        self.0.detached.readers.retain(LiveReader::alive);
        let control = Arc::new(Mutex::new(reader.control));
        self.0.detached.readers.push(LiveReader {
            control: control.clone(),
            probe,
        });
        Ok((
            reader.writers,
            ReaderProcess {
                child: Some(reader.child),
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                control,
            },
        ))
    }
}
