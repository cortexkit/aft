//! Authenticate a hand-over without transmitting the task's private value.

use super::io;
use crate::local_secret::caller::{peer_pid, ProcessIdentity};
use crate::local_secret::refusal::Program;
use ring::hmac;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

pub(super) const VERSION: u8 = 1;
const NONCE_LEN: usize = 32;
const TAG_LEN: usize = 32;
const PROOF_TAG: &[u8] = b"AFT sign-in hand-over\0";

pub(super) type Cookie = [u8; 32];

pub(super) struct Exchange<'a> {
    stream: &'a UnixStream,
    deadline: Instant,
}

impl<'a> Exchange<'a> {
    pub(super) fn new(stream: &'a UnixStream, limit: Duration) -> Self {
        Self {
            stream,
            deadline: Instant::now() + limit,
        }
    }

    pub(super) fn remaining(&self) -> io::Result<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|wait| !wait.is_zero())
            .ok_or(io::ErrorKind::TimedOut.into())
    }

    pub(super) fn stream(&self) -> &UnixStream {
        self.stream
    }

    pub(super) fn read(&self, mut bytes: &mut [u8]) -> io::Result<()> {
        let mut stream = self.stream;
        while !bytes.is_empty() {
            stream.set_read_timeout(Some(self.remaining()?))?;
            match stream.read(bytes) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(count) => bytes = &mut bytes[count..],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub(super) fn write(&self, mut bytes: &[u8]) -> io::Result<()> {
        let mut stream = self.stream;
        while !bytes.is_empty() {
            stream.set_write_timeout(Some(self.remaining()?))?;
            match stream.write(bytes) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(count) => bytes = &bytes[count..],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub(super) fn authenticate_client(&self, cookie: &Cookie) -> io::Result<()> {
        same_user(self.stream)?;
        let mut hello = [0; 1 + NONCE_LEN];
        self.read(&mut hello)?;
        if hello[0] != VERSION {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut reader_nonce = [0; NONCE_LEN];
        getrandom::fill(&mut reader_nonce).map_err(io::Error::other)?;
        let key = hmac::Key::new(hmac::HMAC_SHA256, cookie);
        self.write(&reader_nonce)?;
        let mut proof = [0; TAG_LEN];
        self.read(&mut proof)?;
        hmac::verify(&key, &transcript(b'A', &hello, &reader_nonce), &proof)
            .map_err(|_| denied())?;
        self.write(hmac::sign(&key, &transcript(b'R', &hello, &reader_nonce)).as_ref())
    }

    pub(super) fn authenticate_reader(
        &self,
        cookie: &Cookie,
        reader: ProcessIdentity,
    ) -> io::Result<()> {
        let check_reader = || {
            same_user(self.stream)?;
            let pid = peer_pid(self.stream, Program::Ssh).map_err(|_| denied())?;
            if pid != reader.pid || ProcessIdentity::from_peer_pid(pid) != Some(reader) {
                return Err(denied());
            }
            Ok(())
        };
        check_reader()?;
        let mut hello = [0; 1 + NONCE_LEN];
        hello[0] = VERSION;
        getrandom::fill(&mut hello[1..]).map_err(io::Error::other)?;
        self.write(&hello)?;
        let mut reader_nonce = [0; NONCE_LEN];
        self.read(&mut reader_nonce)?;
        let key = hmac::Key::new(hmac::HMAC_SHA256, cookie);
        self.write(hmac::sign(&key, &transcript(b'A', &hello, &reader_nonce)).as_ref())?;
        let mut proof = [0; TAG_LEN];
        self.read(&mut proof)?;
        hmac::verify(&key, &transcript(b'R', &hello, &reader_nonce), &proof)
            .map_err(|_| denied())?;
        check_reader()?;
        Ok(())
    }
}

fn transcript(role: u8, hello: &[u8; 1 + NONCE_LEN], reader_nonce: &[u8]) -> Vec<u8> {
    // Distinct roles prevent a proof returned by the reader from also proving
    // possession to the reader. Both proofs cover the version and both nonces.
    let mut bytes = PROOF_TAG.to_vec();
    bytes.push(role);
    bytes.extend_from_slice(hello);
    bytes.extend_from_slice(reader_nonce);
    bytes
}

fn denied() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}

fn same_user(stream: &UnixStream) -> io::Result<()> {
    let expected = unsafe { libc::geteuid() };
    #[cfg(target_os = "linux")]
    {
        let mut peer = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: peer and len provide writable storage of the size passed in.
        if unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&raw mut peer).cast(),
                &mut len,
            )
        } == 0
            && len as usize == size_of::<libc::ucred>()
            && peer.uid == expected
        {
            return Ok(());
        }
    }
    #[cfg(target_os = "macos")]
    {
        let (mut uid, mut gid) = (0, 0);
        // SAFETY: getpeereid reads LOCAL_PEERCRED into the two output arguments.
        if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } == 0
            && uid == expected
        {
            return Ok(());
        }
    }
    Err(denied())
}
