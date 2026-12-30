//! Eligibility to receive a saved password on standard input.
//!
//! Unknown native programs are allowed on purpose. The rule excludes obvious
//! forwarders and launchers; it cannot tell what an arbitrary program does, and
//! it never replaces the person's approval of the exact command.

mod names;

pub const RULE_VERSION: u32 = 1;
pub const HEAD_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Platform {
    MacOs,
    Linux,
    Windows,
}

pub struct ProgramFacts<'a> {
    pub platform: Platform,
    /// Absolute path as chosen by the person.
    pub chosen: &'a str,
    /// Absolute path of the same file with every link resolved.
    pub resolved: &'a str,
    pub regular_file: bool,
    /// On Unix, whether any execute bit is set. On Windows, pass true.
    pub executable: bool,
    /// On Unix, setuid, setgid or file capabilities. On Windows, pass false.
    pub raises_rights: bool,
    /// First bytes of the file, up to [`HEAD_BYTES`].
    pub head: &'a [u8],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Refused {
    NotAbsolute,
    NotAFile,
    NotExecutable,
    Script,
    NotAProgram,
    RaisesRights,
    Shell,
    Interpreter,
    RunsPrograms,
    PassesInputOn,
}

impl Refused {
    pub const fn code(self) -> &'static str {
        match self {
            Self::NotAbsolute => "not_absolute",
            Self::NotAFile => "not_a_file",
            Self::NotExecutable => "not_executable",
            Self::Script => "script",
            Self::NotAProgram => "not_a_program",
            Self::RaisesRights => "raises_rights",
            Self::Shell => "shell",
            Self::Interpreter => "interpreter",
            Self::RunsPrograms => "runs_programs",
            Self::PassesInputOn => "passes_input_on",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        Some(match code {
            "not_absolute" => Self::NotAbsolute,
            "not_a_file" => Self::NotAFile,
            "not_executable" => Self::NotExecutable,
            "script" => Self::Script,
            "not_a_program" => Self::NotAProgram,
            "raises_rights" => Self::RaisesRights,
            "shell" => Self::Shell,
            "interpreter" => Self::Interpreter,
            "runs_programs" => Self::RunsPrograms,
            "passes_input_on" => Self::PassesInputOn,
            _ => return None,
        })
    }
}

/// Checks the chosen and resolved paths using only the supplied file facts.
pub fn program_place(facts: &ProgramFacts<'_>) -> Result<(), Refused> {
    let paths = [facts.chosen, facts.resolved];
    if paths.iter().any(|path| !absolute(facts.platform, path)) {
        return Err(Refused::NotAbsolute);
    }
    if !facts.regular_file {
        return Err(Refused::NotAFile);
    }

    let windows = facts.platform == Platform::Windows;
    let leaves = paths.map(|path| leaf(path, windows));
    let scripts = leaves.map(|name| windows && names::script_ending(name));
    if !facts.executable
        || (windows
            && leaves
                .iter()
                .zip(scripts)
                .any(|(name, script)| !script && !has_extension(name, "exe")))
    {
        return Err(Refused::NotExecutable);
    }

    let head = &facts.head[..facts.head.len().min(HEAD_BYTES)];
    if head.starts_with(b"#!") || scripts.contains(&true) {
        return Err(Refused::Script);
    }
    if !native_start(facts.platform, head) {
        return Err(Refused::NotAProgram);
    }

    let named = leaves.map(|name| names::classify(name, facts.platform));
    names::GROUPS
        .iter()
        .map(|(reason, _)| *reason)
        .find(|&reason| {
            named.contains(&Some(reason))
                || (reason == Refused::RaisesRights && facts.raises_rights)
        })
        .map_or(Ok(()), Err)
}

fn absolute(platform: Platform, path: &str) -> bool {
    if path.chars().any(char::is_control) {
        return false;
    }
    if platform != Platform::Windows {
        return path.starts_with('/');
    }
    // Both Win32 path forms must still name a drive, not a UNC share or device
    // namespace. A drive-relative path like C:tool.exe is not absolute.
    if let Some(extended) = path.strip_prefix(r"\\?\") {
        return matches!(extended.as_bytes(), [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic())
            && !extended.contains('/');
    }
    matches!(path.as_bytes(), [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic())
        && !dos_device(leaf(path, true))
}

fn dos_device(component: &str) -> bool {
    // DOS names still describe devices when they appear with an extension.
    let base = component.split(['.', ':']).next().unwrap_or_default();
    let base = base.trim_end_matches(' ');
    ["con", "prn", "aux", "nul", "conin$", "conout$"]
        .iter()
        .any(|name| base.eq_ignore_ascii_case(name))
        || base.get(..3).is_some_and(|prefix| {
            (prefix.eq_ignore_ascii_case("com") || prefix.eq_ignore_ascii_case("lpt"))
                && (matches!(base.as_bytes().get(3..), Some([b'1'..=b'9']))
                    || matches!(&base[3..], "¹" | "²" | "³"))
        })
}

fn leaf(path: &str, windows: bool) -> &str {
    path.rsplit(|c| c == '/' || (windows && c == '\\'))
        .next()
        .unwrap_or_default()
}

fn has_extension(name: &str, extension: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case(extension))
}

fn native_start(platform: Platform, head: &[u8]) -> bool {
    match platform {
        Platform::MacOs => macho_start(head),
        Platform::Linux => head.starts_with(b"\x7fELF"),
        Platform::Windows => pe_start(head),
    }
}

fn macho_start(head: &[u8]) -> bool {
    let big_endian = match head.get(..4) {
        Some(
            b"\xfe\xed\xfa\xce" | b"\xce\xfa\xed\xfe" | b"\xfe\xed\xfa\xcf" | b"\xcf\xfa\xed\xfe",
        ) => {
            return true;
        }
        Some(b"\xca\xfe\xba\xbe" | b"\xca\xfe\xba\xbf") => true,
        Some(b"\xbe\xba\xfe\xca" | b"\xbf\xba\xfe\xca") => false,
        _ => return false,
    };
    let Some(count) = head.get(4..8).and_then(|bytes| bytes.try_into().ok()) else {
        return false;
    };
    // Like file(1), accept a small architecture count, not the Java class
    // minor and major versions that also follow the big-endian fat magic.
    let count = if big_endian {
        u32::from_be_bytes(count)
    } else {
        u32::from_le_bytes(count)
    };
    (1..20).contains(&count)
}

fn pe_start(head: &[u8]) -> bool {
    // MZ also describes DOS programs. The DOS header points to the PE stamp.
    if !head.starts_with(b"MZ") {
        return false;
    }
    let Some(offset) = head.get(60..64).and_then(|bytes| bytes.try_into().ok()) else {
        return false;
    };
    let offset = u32::from_le_bytes(offset) as usize;
    offset >= 64
        && head
            .get(offset..)
            .is_some_and(|rest| rest.starts_with(b"PE\0\0"))
}
