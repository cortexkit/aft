use super::{BgBuffer, StreamKind};
use regex::Regex;
use std::sync::LazyLock;

/// The MSYS2 runtime crashed while starting a program in the Windows sandbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct WindowsMsysRefusal {
    can_ask: bool,
}

impl WindowsMsysRefusal {
    pub(super) fn find(buffer: &BgBuffer, can_ask: bool, max_bytes: usize) -> Option<Self> {
        // Git can pass a hook's diagnostic through either stream. In a pseudoterminal,
        // both StreamKind values refer to the same capture.
        let matches = |stream| {
            let read = buffer.read_stream_bounded(stream, max_bytes);
            // A cut can make a partial line look like a complete diagnostic.
            !read.truncated && read.text.lines().any(is_msys_crash)
        };
        (matches(StreamKind::Stdout)
            || (buffer.stderr_path().is_some() && matches(StreamKind::Stderr)))
        .then_some(Self { can_ask })
    }

    pub(super) fn notice(self) -> String {
        let mut line = "Git hooks and Git Bash can't start in the sandbox with this Git for Windows. They work from version 2.98.0 on.".to_owned();
        if self.can_ask {
            line.push_str(" Ask to run this command outside the sandbox.");
        }
        line
    }
}

fn is_msys_crash(line: &str) -> bool {
    // MSYS2 strace.cc can prefix vapi_fatal's message with the elapsed
    // microseconds, thread, program and PID. The PID fallback uses parens;
    // strace appends an exclamation mark during exec.
    static CRASH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?x)\A
            (?:\x20*-?[0-9]+\x20\[[^\]\r\n]+\]\x20[^\r\n]+\x20(?:[0-9]+|\([0-9]+\))!?\x20)?
            (?:
                (?:(?:[A-Za-z]:)?[\\/]+|[^\s\\/:*?"<>|]+[\\/]+)
                (?:[^\p{Cc}\\/:*?"<>|]+[\\/]+)*[^\p{Cc}\\/:*?"<>|]+
                | [^\s\\/:*?"<>|]+
            )
            (?i:\.exe):\x20\*\*\*\x20fatal\x20error\x20-\x20NtCreateDirectoryObject\(
            \\BaseNamedObjects\\msys-2\.0[^()\s]*\):\x200xC0000022\z"#,
        )
        .expect("valid MSYS2 fatal error pattern")
    });
    CRASH.is_match(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_msys_refusal_matches_the_complete_fatal_diagnostic() {
        const DIAGNOSTIC: &str =
            r": *** fatal error - NtCreateDirectoryObject(\BaseNamedObjects\msys-2.0S5-1888ae32e00d56aa): 0xC0000022";
        for program in [
            "bash.exe",
            r"C:\Program Files\Git\usr\bin\sh.exe",
            "usr/bin/git.exe",
            "other-tool.exe",
            r"      0 [main] bash 1234 C:\Git\usr\bin\bash.exe",
            "    123 [main] sh (5678)! /usr/bin/sh.exe",
        ] {
            let line = format!("{program}{DIAGNOSTIC}");
            assert!(is_msys_crash(&line), "{line}");
        }

        for line in [
            format!("bash{DIAGNOSTIC}"),
            format!("log: bash.exe{DIAGNOSTIC}"),
            format!("bash.exe{DIAGNOSTIC} (access denied)"),
            format!("bash.exe{DIAGNOSTIC}").replace("0xC0000022", "0xC0000034"),
            format!("bash.exe{DIAGNOSTIC}").replace("msys-2.0", "other-2.0"),
            format!("bash.exe{DIAGNOSTIC}").replace("*** fatal error", "warning"),
            format!("0 [main] sh pid sh.exe{DIAGNOSTIC}"),
            "bash.exe: NtCreateDirectoryObject can return 0xC0000022".into(),
        ] {
            assert!(!is_msys_crash(&line), "{line}");
        }
    }
}
