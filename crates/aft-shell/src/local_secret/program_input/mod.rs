//! A single verified command receives the vault's password through stdin.

mod image;
mod target;

use super::approval::{Authorization, Broker, Context};
use super::program_input_shape::ProgramInput;
use super::refusal::{program_input::Reason, Refusal};
use super::statement::{program_input, Request};
use crate::bash_background::BgTaskRegistry;
use crate::secret::{eligibility::CallScopes, vault::Material};
pub use image::{run_entry, ENTRY_ARG};
use std::cell::RefCell;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, IoSlice, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use subc_protocol::scope::ScopeStamp;
use target::Opened;

// The shared local matcher rejects empty values and can mask any nonempty one.
const MIN_CHARACTERS: usize = 1;

pub struct Start<'a> {
    pub input: ProgramInput,
    pub workdir: &'a Path,
    pub path: &'a OsStr,
    pub storage: &'a Path,
    pub project_root: &'a Path,
    pub session: &'a str,
    pub purpose: Option<&'a str>,
    pub scopes: &'a CallScopes,
    pub db: super::cards::CardDb,
    pub registry: &'a BgTaskRegistry,
}

pub struct Handoff {
    opened: Opened,
    input: ProgramInput,
    material: Material,
    stamp: ScopeStamp,
    authorization: Arc<Authorization>,
    lost: tokio::sync::watch::Receiver<bool>,
    notice: Option<File>,
}

impl Start<'_> {
    pub fn authorize(self) -> Result<Handoff, Reason> {
        let stamp = self.scopes.authorization.stamp();
        let authorization = super::authorization::for_call(stamp, self.scopes.lifetime.stamp())
            .ok_or(Reason::Interrupted)?;
        for attempt in 0..2 {
            let opened = Opened::inspect(&self.input, self.workdir, self.path, self.storage)?;
            let utf8 = |path: &Path| path.to_str().map(str::to_owned).ok_or(Reason::Unshowable);
            let mut id = [0; 16];
            getrandom::fill(&mut id)
                .map_err(|_| Reason::Other(Refusal::SecretApprovalUnavailable))?;
            let start_id = id.iter().map(|b| format!("{b:02x}")).collect::<String>();
            let request = Request::program_input(
                stamp,
                &self.input.label,
                program_input::Target::new(
                    utf8(&opened.resolved)?,
                    utf8(&opened.written)?,
                    opened.sha256.clone(),
                    self.input.args.clone(),
                    utf8(&opened.workdir)?,
                    start_id.clone(),
                    self.purpose,
                ),
            )?;
            let broker = Broker::production_sudo(
                Context {
                    stamp: stamp.clone(),
                    project_root: self.project_root.to_path_buf(),
                    session: self.session.into(),
                    task_id: None,
                    approval_waits: None,
                    argv: std::iter::once(utf8(&opened.written)?)
                        .chain(self.input.args.iter().cloned())
                        .collect(),
                    workdir: utf8(&opened.workdir)?,
                    purpose: self.purpose.unwrap_or("Not specified.").into(),
                },
                self.db.clone(),
                authorization.clone(),
            )
            .map_err(Reason::Other)?;
            let lost = broker.lost.clone();
            let pause =
                crate::bash_background::ApprovalWindow::begin().ok_or(Reason::Interrupted)?;
            let receipt = pause.receipt();
            let answer = super::sudo::run_async(async move {
                let approved = broker.program_input(request);
                tokio::pin!(approved);
                loop {
                    tokio::select! {
                        answer = &mut approved => break answer,
                        () = tokio::time::sleep(Duration::from_millis(100)) => {
                            if receipt.as_ref().is_some_and(|receipt| receipt.refused()) {
                                break Err(Reason::Interrupted);
                            }
                        }
                    }
                }
            });
            drop(pause);
            let approved = match answer {
                Err(Reason::Stale) if attempt == 0 => continue,
                other => other?,
            };
            let material = super::sudo::run_async(approved.deliver(|material| {
                if std::str::from_utf8(material.expose())
                    .map_err(|_| Reason::Unusable)?
                    .chars()
                    .count()
                    < MIN_CHARACTERS
                {
                    return Err(Reason::TooShort(MIN_CHARACTERS));
                }
                self.registry.set_local_secret_scrubbing(true);
                self.registry
                    .register_local_secret_mask(self.session, stamp, &start_id, material.expose())
                    .map_err(Reason::Other)?;
                Ok(material)
            }))
            .map_err(Reason::Other)??;
            return Ok(Handoff {
                opened,
                input: self.input,
                material,
                stamp: stamp.clone(),
                authorization,
                lost,
                notice: None,
            });
        }
        Err(Reason::Stale)
    }
}

pub fn refusal(reason: Reason, program: &str, label: &str) -> (&'static str, String) {
    let (code, mut line) = reason.render(program, label);
    if reason == Reason::Refused("script") {
        if let Some(path) = target::postgresql_binary(program) {
            line.push_str(&format!(" The real program is `{}`.", path.display()));
        }
    }
    (code, line)
}

thread_local! {
    static HANDOFF: RefCell<Option<Handoff>> = const { RefCell::new(None) };
    static FAILURE: RefCell<Option<Reason>> = const { RefCell::new(None) };
}

#[cfg(feature = "test-hooks")]
thread_local! {
    static BEFORE_WRITE: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}

#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn before_write_for_test(run: impl FnOnce() + 'static) {
    BEFORE_WRITE.with(|slot| slot.replace(Some(Box::new(run))));
}

pub fn with_handoff<T>(handoff: Handoff, launch: impl FnOnce() -> T) -> (T, Option<Reason>) {
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            HANDOFF.with(|slot| drop(slot.take()));
            FAILURE.with(|slot| slot.take());
        }
    }
    let _clear = Clear;
    HANDOFF.with(|slot| assert!(slot.replace(Some(handoff)).is_none()));
    let result = launch();
    (result, FAILURE.with(RefCell::take))
}

pub(crate) fn pending() -> bool {
    HANDOFF.with(|slot| slot.borrow().is_some())
}

pub(crate) fn launch_args() -> Option<Vec<OsString>> {
    HANDOFF.with(|slot| {
        let hold = slot.borrow();
        let handoff = hold.as_ref()?;
        Some(
            std::iter::once(OsString::from(ENTRY_ARG))
                .chain(std::iter::once(
                    serde_json::to_string(&handoff.opened.identity).ok()?.into(),
                ))
                .chain(std::iter::once(
                    handoff.opened.resolved.as_os_str().to_os_string(),
                ))
                .chain(handoff.input.args.iter().map(OsString::from))
                .collect(),
        )
    })
}

pub(crate) fn is_opened_image(image: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    HANDOFF.with(|slot| {
        slot.borrow().as_ref().is_some_and(|handoff| {
            image.metadata().is_ok_and(|meta| {
                meta.dev() == handoff.opened.identity.file.device
                    && meta.ino() == handoff.opened.identity.file.inode
            })
        })
    })
}

pub(crate) fn notice_pipe(pipe: File) {
    HANDOFF.with(|slot| {
        if let Some(handoff) = slot.borrow_mut().as_mut() {
            handoff.notice = Some(pipe);
        }
    });
}

pub fn workdir(handoff: &Handoff) -> PathBuf {
    handoff.opened.workdir.clone()
}

/// A pending proof leaves stdin and the authorized value in place for the
/// next check. The registry can release its task lock between checks.
pub(crate) fn release_step(
    child: &mut crate::posix_spawn::Child,
    deadline: Instant,
) -> Option<bool> {
    let (handoff, result) = HANDOFF.with(|slot| {
        let mut slot = slot.borrow_mut();
        let result = slot
            .as_ref()
            .ok_or(Reason::Unverified)
            .and_then(|handoff| handoff.advance(child, deadline));
        match result {
            Ok(None) => None,
            other => Some((slot.take(), other)),
        }
    })?;
    drop(child.stdin.take());
    if let Err(reason) = result {
        if reason == Reason::Closed {
            if let Some(mut handoff) = handoff {
                if let Some(mut notice) = handoff.notice.take() {
                    let text = reason
                        .render(&handoff.input.program, &handoff.input.label)
                        .1;
                    let _ = writeln!(notice, "\n{text}");
                }
            }
            return Some(true);
        }
        FAILURE.with(|slot| slot.replace(Some(reason)));
        Some(false)
    } else {
        Some(true)
    }
}

impl Handoff {
    fn advance(
        &self,
        child: &mut crate::posix_spawn::Child,
        deadline: Instant,
    ) -> Result<Option<()>, Reason> {
        if *self.lost.borrow() {
            return Err(Reason::Interrupted);
        }
        if !self.opened.unchanged() || !self.opened.written_matches() {
            return Err(Reason::Unverified);
        }
        if Instant::now() >= deadline {
            #[cfg(target_os = "linux")]
            if image::hidden_launcher(child.id()) {
                return Err(Reason::HiddenProcesses);
            }
            return Err(Reason::Unverified);
        }
        let Some(pid) = image::find(child.id(), &self.opened, deadline) else {
            return if matches!(child.try_wait(), Ok(None)) {
                Ok(None)
            } else {
                Err(Reason::Unverified)
            };
        };
        let mut pipe = child.stdin.take().ok_or(Reason::Unverified)?;
        let _authorized = self
            .authorization
            .hold(&self.stamp)
            .ok_or(Reason::Interrupted)?;
        let lost = self.lost.borrow();
        if *lost {
            return Err(Reason::Interrupted);
        }
        let fd = pipe.as_raw_fd();
        // The freshly created pipe has no other writer. Nonblocking I/O
        // bounds the handoff even if the program never reads. PIPE_BUF is an
        // atomicity guarantee for competing writers, not the pipe's capacity.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0
            || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
            || Instant::now() >= deadline
            || !self.opened.unchanged()
            || !self.opened.written_matches()
        {
            return Err(Reason::Unverified);
        }
        #[cfg(target_os = "macos")]
        if unsafe { libc::kill(pid as i32, libc::SIGCONT) } != 0 {
            return Err(Reason::Closed);
        }
        #[cfg(feature = "test-hooks")]
        BEFORE_WRITE.with(|slot| {
            if let Some(run) = slot.take() {
                run();
            }
        });
        #[cfg(target_os = "linux")]
        verify_stdin(pid, &pipe)?;
        let value = self.material.expose();
        match pipe.write_vectored(&[IoSlice::new(value), IoSlice::new(b"\n")]) {
            Ok(n) if n == value.len() + 1 => Ok(Some(())),
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Err(Reason::Closed),
            _ => Err(Reason::Unverified),
        }
    }
}

#[cfg(target_os = "linux")]
fn verify_stdin(pid: u32, pipe: &File) -> Result<(), Reason> {
    use std::os::unix::fs::MetadataExt;
    let output = pipe.metadata().map_err(|_| Reason::Unverified)?;
    // Bubblewrap and the outer connection supervisor can keep an inherited
    // descriptor, but neither reads it. Verify the receiving program's fd 0.
    match std::fs::metadata(format!("/proc/{pid}/fd/0")) {
        Ok(input) if input.dev() == output.dev() && input.ino() == output.ino() => Ok(()),
        Ok(_) => Err(Reason::Closed),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(Reason::Closed),
        Err(_) => Err(Reason::Unverified),
    }
}
