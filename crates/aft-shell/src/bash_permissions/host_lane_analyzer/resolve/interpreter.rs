//! The second program the kernel starts for a program file: a script's `#!`
//! interpreter, and on Linux an ELF program's dynamic loader. Neither appears
//! in the command, so the analyzer reads them from the file. Each must pass
//! the same program check as the command's own programs: an interpreter the
//! agent can replace would run the agent's code outside the sandbox.

use std::ffi::OsStr;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use super::{canonical_executable, Analyzer, ProgramRefusal, Refusal};
use crate::bash_permissions::host_lane_analyzer::wrappers::{self, Interpreter};

/// Linux follows at most this many interpreters that are themselves scripts.
const MAX_SCRIPT_DEPTH: usize = 4;
/// The longest `#!` line read. Linux reads 256 bytes and macOS 512; a line
/// with no end inside this many bytes is refused rather than guessed at.
const LINE_LIMIT: usize = 512;

impl<F: FnMut(&Path, &Path) -> Result<(), ProgramRefusal>> Analyzer<'_, F> {
    /// Check the interpreter or loader that runs `program` (a canonical
    /// path). The interpreter is not added to the program set: a grant names
    /// the program the person approved, and the interpreter only runs it.
    pub(super) fn check_interpreter(&mut self, program: &Path) -> Result<(), Refusal> {
        let mut current = program.to_path_buf();
        for _ in 0..=MAX_SCRIPT_DEPTH {
            let head = read_head(&current)?;
            let Some(line) = head.strip_prefix(b"#!") else {
                return self.check_loader(&current, &head);
            };
            let line = line_text(line)?;
            let (typed, arg) = split_line(line);
            let typed = Path::new(OsStr::from_bytes(typed));
            if !typed.is_absolute() {
                return Err(Refusal::RelativeProgram);
            }
            let canonical = canonical_executable(typed)?;
            (self.check_program)(typed, &canonical).map_err(Refusal::ProgramPolicy)?;
            current = match wrappers::interpreter(typed, &canonical)? {
                Interpreter::Direct => canonical,
                Interpreter::Env => self.env_program(arg)?,
            };
        }
        Err(Refusal::UnresolvedProgram)
    }

    /// The program `#!/usr/bin/env NAME` starts. Options (`-S`, `-i`) and
    /// assignments are refused; a bare name is found on the launch `PATH`
    /// the same way `env` finds it.
    fn env_program(&mut self, arg: &[u8]) -> Result<std::path::PathBuf, Refusal> {
        let name = std::str::from_utf8(arg).map_err(|_| Refusal::ProgramPath)?;
        if name.is_empty()
            || name.starts_with('-')
            || name.contains('=')
            || name.contains([' ', '\t'])
        {
            return Err(Refusal::WrapperGrammar);
        }
        let typed = if name.contains('/') {
            let path = Path::new(name);
            if !path.is_absolute() {
                return Err(Refusal::RelativeProgram);
            }
            path.to_path_buf()
        } else {
            let path = self.path.ok_or(Refusal::UnresolvedProgram)?;
            let mut found = None;
            for entry in std::env::split_paths(path) {
                if !entry.is_absolute() {
                    return Err(Refusal::RelativePathEntry);
                }
                let hit = entry.join(name);
                if super::executable_file(&hit) {
                    found = Some(hit);
                    break;
                }
            }
            found.ok_or(Refusal::UnresolvedProgram)?
        };
        let canonical = canonical_executable(&typed)?;
        (self.check_program)(&typed, &canonical).map_err(Refusal::ProgramPolicy)?;
        // The program env starts is a plain interpreter, never another
        // wrapper: `#!/usr/bin/env timeout ...` is refused like any other.
        if wrappers::interpreter(&typed, &canonical)? == Interpreter::Env {
            return Err(Refusal::Dispatcher);
        }
        Ok(canonical)
    }

    /// The ELF dynamic loader (`PT_INTERP`) named by a Linux program. macOS
    /// programs name `/usr/lib/dyld`, which the system volume protects.
    #[cfg(target_os = "linux")]
    fn check_loader(&mut self, program: &Path, head: &[u8]) -> Result<(), Refusal> {
        let Some(loader) = elf_interpreter(program, head)? else {
            return Ok(());
        };
        let loader = Path::new(OsStr::from_bytes(&loader));
        if !loader.is_absolute() {
            return Err(Refusal::RelativeProgram);
        }
        let canonical = loader
            .canonicalize()
            .map_err(|_| Refusal::UnresolvedProgram)?;
        super::representable_path(&canonical)?;
        (self.check_program)(loader, &canonical).map_err(Refusal::ProgramPolicy)
    }

    #[cfg(not(target_os = "linux"))]
    fn check_loader(&mut self, _program: &Path, _head: &[u8]) -> Result<(), Refusal> {
        Ok(())
    }
}

/// The first bytes of a program file. A file that cannot be read cannot be
/// checked for an interpreter, so it is refused.
fn read_head(path: &Path) -> Result<Vec<u8>, Refusal> {
    let mut head = Vec::with_capacity(LINE_LIMIT);
    std::fs::File::open(path)
        .and_then(|file| file.take(LINE_LIMIT as u64).read_to_end(&mut head))
        .map_err(|_| Refusal::UnresolvedProgram)?;
    Ok(head)
}

/// The `#!` line up to its end. A line that does not end within the bytes
/// read, or that holds a NUL byte, is refused.
fn line_text(line: &[u8]) -> Result<&[u8], Refusal> {
    let end = line
        .iter()
        .position(|&byte| byte == b'\n')
        .ok_or(Refusal::ProgramPath)?;
    let line = &line[..end];
    if line.contains(&0) {
        return Err(Refusal::ProgramPath);
    }
    Ok(line)
}

/// Split a `#!` line as Linux does: the interpreter is the first word after
/// spaces and tabs, and the rest, trimmed, is one optional argument.
fn split_line(line: &[u8]) -> (&[u8], &[u8]) {
    let blank = |byte: &u8| matches!(byte, b' ' | b'\t' | b'\r');
    let start = line.iter().position(|b| !blank(b)).unwrap_or(line.len());
    let line = &line[start..];
    let end = line.iter().position(blank).unwrap_or(line.len());
    let (interpreter, rest) = line.split_at(end);
    let first = rest.iter().position(|b| !blank(b)).unwrap_or(rest.len());
    let last = rest
        .iter()
        .rposition(|b| !blank(b))
        .map_or(first, |i| i + 1);
    (interpreter, &rest[first..last.max(first)])
}

/// The `PT_INTERP` path of an ELF file, if it has one. A file that is not
/// ELF has none; an ELF file whose headers cannot be read is refused.
#[cfg(target_os = "linux")]
fn elf_interpreter(program: &Path, head: &[u8]) -> Result<Option<Vec<u8>>, Refusal> {
    use std::io::{Seek, SeekFrom};
    const PT_INTERP: u32 = 3;
    if !head.starts_with(b"\x7fELF") || head.len() < 64 {
        return Ok(None);
    }
    let bad = || Refusal::UnresolvedProgram;
    let wide = match head[4] {
        1 => false,
        2 => true,
        _ => return Err(bad()),
    };
    let little = match head[5] {
        1 => true,
        2 => false,
        _ => return Err(bad()),
    };
    let int = |bytes: &[u8]| -> u64 {
        let mut value = 0u64;
        for (index, byte) in bytes.iter().enumerate() {
            let shift = if little {
                index
            } else {
                bytes.len() - 1 - index
            };
            value |= u64::from(*byte) << (8 * shift);
        }
        value
    };
    let (phoff, phentsize, phnum) = if wide {
        (int(&head[32..40]), int(&head[54..56]), int(&head[56..58]))
    } else {
        (int(&head[28..32]), int(&head[42..44]), int(&head[44..46]))
    };
    if phnum > 512 || phentsize < if wide { 56 } else { 32 } || phentsize > 256 {
        return Err(bad());
    }
    let mut file = std::fs::File::open(program).map_err(|_| bad())?;
    let mut headers = vec![0; (phentsize * phnum) as usize];
    file.seek(SeekFrom::Start(phoff)).map_err(|_| bad())?;
    file.read_exact(&mut headers).map_err(|_| bad())?;
    for header in headers.chunks_exact(phentsize as usize) {
        if int(&header[0..4]) as u32 != PT_INTERP {
            continue;
        }
        let (offset, size) = if wide {
            (int(&header[8..16]), int(&header[32..40]))
        } else {
            (int(&header[4..8]), int(&header[16..20]))
        };
        if size == 0 || size > 4096 {
            return Err(bad());
        }
        let mut path = vec![0; size as usize];
        file.seek(SeekFrom::Start(offset)).map_err(|_| bad())?;
        file.read_exact(&mut path).map_err(|_| bad())?;
        // The path is stored with its terminating NUL.
        if path.pop() != Some(0) || path.contains(&0) {
            return Err(bad());
        }
        return Ok(Some(path));
    }
    Ok(None)
}
