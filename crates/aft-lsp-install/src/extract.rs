use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use flate2::read::MultiGzDecoder;
use xz2::{read::XzDecoder, stream::Stream};

use crate::{http::check_cancel, tables::ArchiveType};

const MAX_EXTRACT_BYTES: u64 = 1024 * 1024 * 1024;
const BLOCK: usize = 128 * 1024;

pub(crate) fn extract(
    archive: &Path,
    kind: ArchiveType,
    staging: &Path,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<()> {
    let file = File::open(archive)?;
    let mut output = Output {
        root: staging.canonicalize()?,
        staged_files: HashSet::new(),
        remaining: MAX_EXTRACT_BYTES,
        cancelled,
    };
    match kind {
        ArchiveType::Zip => unzip(file, &mut output),
        ArchiveType::TarGz => untar(MultiGzDecoder::new(file), &mut output),
        ArchiveType::TarXz => {
            let stream = Stream::new_stream_decoder(128 * 1024 * 1024, 0).map_err(invalid)?;
            untar(XzDecoder::new_stream(file, stream), &mut output)
        }
    }?;
    check_cancel(cancelled)
}

/// Some releases put everything inside one folder, others put the program at
/// the top, and the same project can do both on different systems. If the
/// program is only found inside the archive's single top folder, make that
/// folder the root. Later steps then use the same paths for both kinds.
pub(crate) fn unwrap_single_folder(extracted: &Path, program: &Path) -> io::Result<()> {
    let has_program = |root: &Path| {
        fs::symlink_metadata(root.join(program)).is_ok_and(|meta| meta.file_type().is_file())
    };
    if has_program(extracted) {
        return Ok(());
    }
    let mut entries = fs::read_dir(extracted)?;
    let (Some(only), None) = (entries.next().transpose()?, entries.next()) else {
        return Ok(());
    };
    // Windows can't remove a folder while it is still being listed.
    drop(entries);
    if !only.file_type()?.is_dir() || !has_program(&only.path()) {
        return Ok(());
    }
    let unwrapped = extracted.with_file_name("unwrapped");
    fs::rename(only.path(), &unwrapped)?;
    fs::remove_dir(extracted)?;
    fs::rename(unwrapped, extracted)
}

fn untar(reader: impl Read, output: &mut Output<'_>) -> io::Result<()> {
    // Limit metadata, padding and data even while the tar parser consumes
    // extended headers (before yielding a file to the extraction loop).
    let mut archive = tar::Archive::new(TarInput {
        reader,
        read: 0,
        cancelled: output.cancelled,
    });
    for member in archive.entries()? {
        check_cancel(output.cancelled)?;
        let mut member = member?;
        let path = member_path(&member.path_bytes())?;
        let kind = member.header().entry_type();
        if kind.is_dir() {
            output.directory(&path)?;
        } else if kind.is_file() {
            let size = member.size();
            output.file(&path, size, &mut member)?;
        } else if kind.is_hard_link() {
            let target = member
                .link_name_bytes()
                .ok_or_else(|| invalid("archive hard link has no target"))?;
            output.hard_link(&path, &member_path(&target)?)?;
        } else if kind.is_symlink() {
            return Err(invalid("archive contains a symlink"));
        } else {
            return Err(invalid("archive contains a special file"));
        }
    }
    Ok(())
}

struct TarInput<'a, R> {
    reader: R,
    read: u64,
    cancelled: &'a dyn Fn() -> bool,
}

impl<R: Read> Read for TarInput<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // std::io retries Interrupted reads. Use a terminal error here; the
        // caller classifies cancellation from the same flag after extraction.
        if (self.cancelled)() {
            return Err(io::Error::other("archive extraction cancelled"));
        }
        let len = buf.len().min(BLOCK);
        let count = self.reader.read(&mut buf[..len])?;
        self.read += count as u64;
        if self.read > MAX_EXTRACT_BYTES {
            return Err(too_large());
        }
        Ok(count)
    }
}

fn unzip(reader: File, output: &mut Output<'_>) -> io::Result<()> {
    let reader = ZipInput {
        reader,
        cancelled: output.cancelled,
    };
    let mut archive = zip::ZipArchive::new(reader).map_err(invalid)?;
    for index in 0..archive.len() {
        check_cancel(output.cancelled)?;
        let mut member = archive.by_index(index).map_err(invalid)?;
        let name = member.name().map_err(invalid)?;
        let path = member_path(name.as_bytes())?;
        match member.unix_mode().unwrap_or_default() & 0o170000 {
            0 | 0o040000 | 0o100000 => {}
            0o120000 => return Err(invalid("archive contains a symlink")),
            _ => return Err(invalid("archive contains a special file")),
        }
        if member.is_dir() {
            if member.size() != 0 {
                return Err(invalid("zip directory has file data"));
            }
            output.directory(&path)?;
        } else {
            let size = member.size();
            output.file(&path, size, &mut member)?;
        }
    }
    Ok(())
}

struct ZipInput<'a> {
    reader: File,
    cancelled: &'a dyn Fn() -> bool,
}

impl Read for ZipInput<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if (self.cancelled)() {
            return Err(io::Error::other("archive extraction cancelled"));
        }
        let len = buf.len().min(BLOCK);
        self.reader.read(&mut buf[..len])
    }
}

impl Seek for ZipInput<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        if (self.cancelled)() {
            return Err(io::Error::other("archive extraction cancelled"));
        }
        self.reader.seek(pos)
    }
}

fn member_path(bytes: &[u8]) -> io::Result<PathBuf> {
    let path = std::str::from_utf8(bytes).map_err(invalid)?;
    if path.starts_with('/') || path.contains(['\\', ':', '\0']) {
        return Err(invalid("archive entry escapes the staging directory"));
    }
    let mut relative = PathBuf::new();
    for part in path.split('/') {
        match part {
            "" | "." => continue,
            ".." => return Err(invalid("archive entry escapes the staging directory")),
            _ => {}
        }
        // Windows aliases trailing dots/spaces and gives DOS device names
        // meaning even under an ordinary directory.
        if cfg!(windows) && !windows_name(part) {
            return Err(invalid("archive entry uses a reserved Windows path"));
        }
        relative.push(part);
    }
    Ok(relative)
}

fn windows_name(part: &str) -> bool {
    if part.ends_with(['.', ' ']) || part.contains(['<', '>', '"', '|', '?', '*']) {
        return false;
    }
    let stem = part
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "AUX" | "CON" | "NUL" | "PRN" | "CONIN$" | "CONOUT$"
    ) && !["COM", "LPT"].into_iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|suffix| {
            matches!(suffix.as_bytes(), [b'1'..=b'9']) || matches!(suffix, "¹" | "²" | "³")
        })
    })
}

struct Output<'a> {
    root: PathBuf,
    staged_files: HashSet<PathBuf>,
    remaining: u64,
    cancelled: &'a dyn Fn() -> bool,
}

impl Output<'_> {
    fn directory(&self, relative: &Path) -> io::Result<PathBuf> {
        let mut path = self.root.clone();
        for component in relative.components() {
            check_cancel(self.cancelled)?;
            path.push(component.as_os_str());
            match fs::create_dir(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            if !fs::symlink_metadata(&path)?.file_type().is_dir() {
                return Err(invalid("archive parent is not a real directory"));
            }
            self.check_contained(&path)?;
        }
        Ok(path)
    }

    fn destination(&self, relative: &Path) -> io::Result<PathBuf> {
        let Some((parent, name)) = relative.parent().zip(relative.file_name()) else {
            return Err(invalid("archive file has an empty name"));
        };
        Ok(self.directory(parent)?.join(name))
    }

    fn check_contained(&self, path: &Path) -> io::Result<()> {
        if !path.canonicalize()?.starts_with(&self.root) {
            return Err(invalid(
                "canonical archive path escapes the staging directory",
            ));
        }
        Ok(())
    }

    fn file(&mut self, relative: &Path, size: u64, reader: impl Read) -> io::Result<()> {
        if size > self.remaining {
            return Err(too_large());
        }
        let path = self.destination(relative)?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        self.check_contained(&path)?;
        let count = copy_capped(reader, &mut file, self.remaining, self.cancelled)?;
        if count != size {
            return Err(invalid("archive member size does not match its header"));
        }
        self.remaining -= count;
        self.staged_files.insert(relative.to_owned());
        Ok(())
    }

    fn hard_link(&mut self, relative: &Path, target: &Path) -> io::Result<()> {
        if !self.staged_files.contains(target) {
            return Err(invalid(
                "archive hard link target is not an already staged file",
            ));
        }
        let target = self.root.join(target);
        self.check_contained(&target)?;
        if !fs::symlink_metadata(&target)?.file_type().is_file() {
            return Err(invalid("archive hard link target is not a regular file"));
        }
        let path = self.destination(relative)?;
        fs::hard_link(target, &path)?;
        self.check_contained(&path)?;
        self.staged_files.insert(relative.to_owned());
        Ok(())
    }
}

pub(crate) fn copy_staged_file(
    source: &Path,
    destination: &Path,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<()> {
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)?;
    copy_capped(
        File::open(source)?,
        &mut output,
        MAX_EXTRACT_BYTES,
        cancelled,
    )?;
    Ok(())
}

fn copy_capped(
    mut reader: impl Read,
    mut writer: impl Write,
    limit: u64,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<u64> {
    let mut bytes = vec![0; BLOCK];
    let mut written = 0;
    loop {
        check_cancel(cancelled)?;
        let count = reader.read(&mut bytes)?;
        if count == 0 {
            return Ok(written);
        }
        written += count as u64;
        if written > limit {
            return Err(too_large());
        }
        writer.write_all(&bytes[..count])?;
    }
}

fn invalid(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn too_large() -> io::Error {
    invalid("uncompressed archive exceeds 1 GiB")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tar_xz_extracts_a_regular_file() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("archive.tar.xz");
        let file = File::create(&archive).unwrap();
        let mut tar = tar::Builder::new(xz2::write::XzEncoder::new(file, 0));
        let bytes = b"fixture payload";
        let mut header = tar::Header::new_ustar();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        tar.append_data(&mut header, "nested/file", bytes.as_slice())
            .unwrap();
        tar.into_inner().unwrap().finish().unwrap();
        let stage = temp.path().join("stage");
        fs::create_dir(&stage).unwrap();
        extract(&archive, ArchiveType::TarXz, &stage, &|| false).unwrap();
        assert_eq!(fs::read(stage.join("nested/file")).unwrap(), bytes);
    }
}
