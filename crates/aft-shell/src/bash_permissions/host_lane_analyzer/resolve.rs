use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CString, OsStr, OsString};
use std::fmt::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use crate::bash_background::BashShell;

use super::syntax::{self, Condition, List, Pipeline, Word};
use super::wrappers;
use super::{Analysis, NotProvable as Refusal, ProgramRefusal};

mod interpreter;

type Folders = BTreeSet<Option<PathBuf>>;

struct Outcomes {
    success: Folders,
    failure: Folders,
}

impl Outcomes {
    fn unchanged(folders: Folders) -> Self {
        Self {
            success: folders.clone(),
            failure: folders,
        }
    }

    fn join(mut self) -> Folders {
        self.success.append(&mut self.failure);
        self.success
    }
}

pub(super) fn analyze(
    command: &str,
    shell: BashShell,
    shell_path: &Path,
    working_folder: &Path,
    environment: &BTreeMap<OsString, OsString>,
    mut check_program: impl FnMut(&Path, &Path) -> Result<(), ProgramRefusal>,
) -> Result<Analysis, Refusal> {
    if shell != BashShell::Bash || !shell_path.is_absolute() {
        return Err(Refusal::LaunchShell);
    }
    let launch_shell = canonical_executable(shell_path).map_err(|_| Refusal::LaunchShell)?;
    if launch_shell.file_name() != Some(OsStr::new("bash")) {
        return Err(Refusal::LaunchShell);
    }
    check_program(shell_path, &launch_shell).map_err(Refusal::ProgramPolicy)?;

    // Missing locale keys in the prepared environment must stay unset.
    if !crate::agent_child_env::launch_locale_is_safe(|name| {
        environment.get(OsStr::new(name)).cloned()
    }) {
        return Err(Refusal::Locale);
    }
    for key in environment.keys() {
        let key = key.to_str().ok_or(Refusal::LoaderEnvironment)?;
        if key != "PATH" && super::is_loader_key(key) {
            return Err(Refusal::LoaderEnvironment);
        }
    }

    let script = syntax::parse(command)?;
    let mut analyzer = Analyzer {
        path: environment.get(OsStr::new("PATH")).map(OsString::as_os_str),
        programs: BTreeSet::new(),
        pins: BTreeMap::new(),
        check_program,
    };
    let mut folders = Folders::from([canonical_folder(working_folder)]);
    for List(first, rest) in &script.0 {
        let mut outcomes = analyzer.pipeline(first, folders)?;
        for (condition, pipeline) in rest {
            outcomes = match condition {
                Condition::Success => {
                    let mut next = analyzer.pipeline(pipeline, outcomes.success)?;
                    next.failure.append(&mut outcomes.failure);
                    next
                }
                Condition::Failure => {
                    let mut next = analyzer.pipeline(pipeline, outcomes.failure)?;
                    next.success.append(&mut outcomes.success);
                    next
                }
            };
        }
        folders = outcomes.join();
    }
    if analyzer.programs.is_empty() {
        return Err(Refusal::NoPrograms);
    }
    Ok(Analysis {
        programs: analyzer.programs,
        pin_prefix: pin_prefix(&analyzer.pins),
    })
}

struct Analyzer<'a, F> {
    path: Option<&'a OsStr>,
    programs: BTreeSet<PathBuf>,
    pins: BTreeMap<String, PathBuf>,
    check_program: F,
}

impl<F: FnMut(&Path, &Path) -> Result<(), ProgramRefusal>> Analyzer<'_, F> {
    fn pipeline(&mut self, pipeline: &Pipeline, folders: Folders) -> Result<Outcomes, Refusal> {
        if let [simple] = pipeline.0.as_slice() {
            return self.simple(simple, folders);
        }
        // In the noninteractive payload, pipeline stages have independent
        // working folders; `cd` in one stage cannot affect another stage.
        for stage in &pipeline.0 {
            self.simple(stage, folders.clone())?;
        }
        Ok(Outcomes::unchanged(folders))
    }

    fn simple(&mut self, simple: &[Word], folders: Folders) -> Result<Outcomes, Refusal> {
        let (command, args) = simple.split_first().ok_or(Refusal::Parse)?;
        if command.glob || command.text.is_empty() {
            return Err(Refusal::CommandWord);
        }
        if command.text == "cd" {
            return cd(args, folders);
        }
        let canonical = if command.text.contains('/') {
            self.resolve_explicit(&command.text)?
        } else {
            if builtin(&command.text) {
                return Err(Refusal::Builtin);
            }
            if command.text.starts_with('-') || !command.text.bytes().all(bare_name_byte) {
                return Err(Refusal::CommandWord);
            }
            self.resolve_bare(&command.text, &folders)?
        };
        let initial = wrappers::Invocation {
            program: command,
            args,
            find_action: false,
        };
        let mut pending = wrappers::children(initial, &canonical)?;
        pending.reverse();
        while let Some(invocation) = pending.pop() {
            let canonical = self.resolve_explicit(&invocation.program.text)?;
            pending.extend(
                wrappers::children(invocation, &canonical)?
                    .into_iter()
                    .rev(),
            );
        }
        Ok(Outcomes::unchanged(folders))
    }

    fn resolve_explicit(&mut self, name: &str) -> Result<PathBuf, Refusal> {
        let path = Path::new(name);
        if !path.is_absolute() {
            return Err(Refusal::RelativeProgram);
        }
        self.record(path)
    }

    fn resolve_bare(&mut self, name: &str, folders: &Folders) -> Result<PathBuf, Refusal> {
        let path = self.path.ok_or(Refusal::UnresolvedProgram)?;
        let mut common = None;
        for folder in folders {
            let mut found = None;
            for entry in std::env::split_paths(path) {
                let hit = if entry.is_absolute() {
                    entry.join(name)
                } else {
                    folder
                        .as_ref()
                        .ok_or(Refusal::WorkingFolder)?
                        .join(entry)
                        .join(name)
                };
                if executable_file(&hit) {
                    found = Some(self.record(&hit)?);
                    break;
                }
            }
            let hit = found.ok_or(Refusal::UnresolvedProgram)?;
            if common.as_ref().is_some_and(|earlier| earlier != &hit) {
                return Err(Refusal::AmbiguousPath);
            }
            common = Some(hit);
        }
        let hit = common.ok_or(Refusal::UnresolvedProgram)?;
        match self.pins.entry(name.to_owned()) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(hit.clone());
            }
            std::collections::btree_map::Entry::Occupied(slot) if slot.get() != &hit => {
                return Err(Refusal::AmbiguousPath);
            }
            _ => {}
        }
        Ok(hit)
    }

    fn record(&mut self, path: &Path) -> Result<PathBuf, Refusal> {
        let canonical = canonical_executable(path)?;
        (self.check_program)(path, &canonical).map_err(Refusal::ProgramPolicy)?;
        self.programs.insert(canonical.clone());
        if self.programs.len() > 32 {
            return Err(Refusal::TooManyPrograms);
        }
        self.check_interpreter(&canonical)?;
        Ok(canonical)
    }
}

fn cd(args: &[Word], folders: Folders) -> Result<Outcomes, Refusal> {
    let [arg] = args else {
        return Err(Refusal::CdArgument);
    };
    let target = Path::new(&arg.text);
    if arg.glob
        || arg.text.starts_with('-')
        || target.components().any(|part| part == Component::ParentDir)
    {
        return Err(Refusal::CdArgument);
    }
    if arg.text.is_empty() {
        return Ok(Outcomes::unchanged(folders));
    }
    let success = if target.is_absolute() {
        Folders::from([canonical_folder(target)])
    } else {
        folders
            .iter()
            .map(|folder| {
                folder
                    .as_ref()
                    .and_then(|folder| canonical_folder(&folder.join(target)))
            })
            .collect()
    };
    Ok(Outcomes {
        success,
        failure: folders,
    })
}

fn canonical_folder(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let canonical = path.canonicalize().ok()?;
    canonical.is_dir().then_some(canonical)
}

fn executable_file(path: &Path) -> bool {
    let Ok(path_bytes) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    path.metadata().is_ok_and(|metadata| metadata.is_file())
        // SAFETY: CString supplies a live, NUL-terminated path.
        && unsafe { libc::access(path_bytes.as_ptr(), libc::X_OK) } == 0
}

fn canonical_executable(path: &Path) -> Result<PathBuf, Refusal> {
    if !executable_file(path) {
        return Err(Refusal::UnresolvedProgram);
    }
    let canonical = path
        .canonicalize()
        .map_err(|_| Refusal::UnresolvedProgram)?;
    representable_path(&canonical)?;
    Ok(canonical)
}

pub(super) fn representable_path(path: &Path) -> Result<(), Refusal> {
    path.to_str()
        .filter(|text| text.len() <= 1024 && !text.contains('\0'))
        .map(|_| ())
        .ok_or(Refusal::ProgramPath)
}

fn bare_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'+' | b'-')
}

fn builtin(name: &str) -> bool {
    matches!(
        name,
        "." | ":"
            | "["
            | "alias"
            | "bg"
            | "bind"
            | "break"
            | "builtin"
            | "caller"
            | "command"
            | "compgen"
            | "complete"
            | "compopt"
            | "continue"
            | "declare"
            | "dirs"
            | "disown"
            | "echo"
            | "enable"
            | "eval"
            | "exec"
            | "exit"
            | "export"
            | "false"
            | "fc"
            | "fg"
            | "getopts"
            | "hash"
            | "help"
            | "history"
            | "jobs"
            | "kill"
            | "let"
            | "local"
            | "logout"
            | "mapfile"
            | "popd"
            | "printf"
            | "pushd"
            | "pwd"
            | "read"
            | "readarray"
            | "readonly"
            | "return"
            | "set"
            | "shift"
            | "shopt"
            | "source"
            | "suspend"
            | "test"
            | "times"
            | "trap"
            | "true"
            | "type"
            | "typeset"
            | "ulimit"
            | "umask"
            | "unalias"
            | "unset"
            | "wait"
    )
}

fn pin_prefix(pins: &BTreeMap<String, PathBuf>) -> String {
    let mut prefix =
        String::from("builtin set +o posix && builtin shopt -u checkhash || exit 126\n");
    for (name, canonical) in pins {
        // Path text was validated before it was entered in the pin map.
        let path = canonical.to_str().expect("validated UTF-8 program path");
        let path = path.replace('\'', "'\\''");
        writeln!(prefix, "builtin hash -p '{path}' '{name}' || exit 126")
            .expect("writing to String");
    }
    prefix
}
