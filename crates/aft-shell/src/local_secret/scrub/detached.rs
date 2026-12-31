use super::{Session, Sessions};
use crate::local_secret::output_reader::{self, Control, ReaderStatus};
use std::collections::HashSet;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use zeroize::Zeroizing;

#[derive(Default)]
pub(super) struct SessionReaders {
    masks: Vec<(String, Zeroizing<Vec<u8>>)>,
    readers: Vec<LiveReader>,
    registered: bool,
    revoked: HashSet<PathBuf>,
    recovered: HashSet<PathBuf>,
}

struct LiveReader {
    task_id: String,
    control: Arc<Mutex<Control>>,
    probe: File,
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    pub(crate) static LAST_READER_PID: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(feature = "test-support")]
pub fn last_reader_pid_for_test() -> u32 {
    LAST_READER_PID.get()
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
    pub(super) fn revoke_restart_previews(
        &mut self,
        session_dir: Option<&Path>,
        revoke: impl FnOnce(&Path) -> io::Result<()>,
    ) -> io::Result<()> {
        // Keep this even if the session drops its masks: the reader cannot
        // learn values from the new daemon.
        self.registered = true;
        if let Some(dir) = session_dir.filter(|dir| !self.revoked.contains(*dir)) {
            revoke(dir)?;
            self.revoked.insert(dir.to_owned());
        }
        Ok(())
    }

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
    pub(crate) fn checkpoint_restart_preview(
        &self,
        session_id: &str,
        session_dir: &Path,
        task_id: &str,
        checkpoint: impl FnOnce() -> bool,
    ) {
        let session = self.session(session_id);
        let mut owner = session.lock().unwrap();
        if owner
            .detached
            .readers
            .iter()
            .any(|reader| reader.task_id == task_id)
            && checkpoint()
        {
            // A password approved after this checkpoint must invalidate it
            // before the program can receive that password.
            owner.detached.revoked.remove(session_dir);
        }
    }

    pub(crate) fn claim_restart_preview(
        &self,
        session_id: &str,
        path: &Path,
        claim: impl FnOnce() -> bool,
    ) {
        let session = self.session(session_id);
        let mut owner = session.lock().unwrap();
        if !owner.detached.registered && claim() {
            owner.detached.recovered.insert(path.to_owned());
        }
    }

    pub(crate) fn can_preview_recovered_capture(&self, session_id: &str, path: &Path) -> bool {
        let session = self.session(session_id);
        let owner = session.lock().unwrap();
        !owner.detached.registered && owner.detached.recovered.contains(path)
    }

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
        task_id: &str,
        outputs: [File; 2],
        lock: File,
        probe: File,
    ) -> io::Result<([File; 2], ReaderProcess)> {
        let mut reader = output_reader::spawn(outputs, lock)?;
        #[cfg(any(test, feature = "test-support"))]
        LAST_READER_PID.set(reader.child.id());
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
            task_id: task_id.to_owned(),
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
