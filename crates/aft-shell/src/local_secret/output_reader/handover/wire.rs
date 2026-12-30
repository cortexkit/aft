use super::auth::Exchange;
use super::io;
use crate::local_secret::ancillary;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use zeroize::Zeroizing;

const MAX_BYTES: usize = 8192;
pub(super) const MAX_DESCRIPTORS: usize = 3;
const HANDLES: u8 = b'H';

pub(crate) struct Material {
    pub(crate) bytes: Zeroizing<Vec<u8>>,
    pub(crate) descriptors: Vec<OwnedFd>,
}

impl Material {
    pub(super) fn write(&self, exchange: &Exchange<'_>) -> io::Result<()> {
        if self.bytes.is_empty()
            || self.bytes.len() > MAX_BYTES
            || !(1..=MAX_DESCRIPTORS).contains(&self.descriptors.len())
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let descriptors = self.descriptors.iter().map(AsFd::as_fd).collect::<Vec<_>>();
        // Attach rights to just the first byte. A short stream write after
        // that byte must not send another copy of the descriptors.
        exchange
            .stream()
            .set_write_timeout(Some(exchange.remaining()?))?;
        if ancillary::send(exchange.stream().as_raw_fd(), &[HANDLES], &descriptors)? != 1 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        exchange.write(&[descriptors.len() as u8])?;
        exchange.write(&(self.bytes.len() as u16).to_be_bytes())?;
        exchange.write(&self.bytes)
    }

    pub(super) fn read(exchange: &Exchange<'_>) -> io::Result<Self> {
        let mut first = [0];
        let received = loop {
            let mut socket = libc::pollfd {
                fd: exchange.stream().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let wait = exchange.remaining()?.as_millis().max(1);
            // SAFETY: socket describes one live descriptor.
            let result = unsafe { libc::poll(&mut socket, 1, wait.min(i32::MAX as u128) as i32) };
            if result < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if result == 0 {
                continue;
            }
            #[cfg(target_os = "linux")]
            let received = ancillary::receive(socket.fd, &mut first);
            // Darwin sets FD_CLOEXEC after receiving, not as part of recvmsg.
            #[cfg(target_os = "macos")]
            let received = crate::process_spawn::with_spawn_lock(|_| {
                ancillary::receive(socket.fd, &mut first)
            });
            match received {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue
                }
                result => break result?,
            }
        };
        if received.truncated
            || received.bytes != 1
            || first != [HANDLES]
            || !(1..=MAX_DESCRIPTORS).contains(&received.descriptors.len())
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut header = [0; 3];
        exchange.read(&mut header)?;
        let length = usize::from(u16::from_be_bytes([header[1], header[2]]));
        if usize::from(header[0]) != received.descriptors.len()
            || !(1..=MAX_BYTES).contains(&length)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut bytes = Zeroizing::new(vec![0; length]);
        exchange.read(&mut bytes)?;
        Ok(Self {
            bytes,
            descriptors: received.descriptors,
        })
    }
}
