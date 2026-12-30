use aft_db::asked_programs::{CallRule, Only, ProgramEntry, Subcommand};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub(super) fn script(
    rule: ProgramEntry,
    suppressed: Option<&str>,
    real: &Path,
    client: &[u8],
) -> Vec<u8> {
    let mut out = b"#!/bin/sh\n".to_vec();
    match rule.invocation.calls {
        CallRule::Only(Only::Subcommands(commands)) => {
            out.extend(b"for arg do\n  case $arg in\n    ");
            let mut first = true;
            for command in super::shim_policy::remaining_words(commands, suppressed) {
                let (word, prefix) = match command {
                    Subcommand::Exact(word) => (word, false),
                    Subcommand::Prefix(word) => (word, true),
                    Subcommand::Sequence(words) => (words[0], false),
                };
                if !first {
                    out.push(b'|');
                }
                first = false;
                quote(&mut out, OsStr::new(word));
                if prefix {
                    out.push(b'*');
                }
            }
            out.extend(b") ");
            out.extend(client);
            out.extend(b"    ;;\n  esac\ndone\n");
        }
        CallRule::Only(Only::CodesignWithIdentity) => {
            out.extend(CODESIGN_SCAN.as_bytes());
            out.extend(client);
            out.extend(b"fi\n");
        }
        _ => {
            return {
                out.extend(client);
                out
            }
        }
    }
    out.extend(exec(real, &[]));
    out
}

const CODESIGN_SCAN: &str = "seen=0
pending=0
identity=
for arg do
  if [ \"$pending\" = 1 ]; then
    identity=$arg
    pending=0
  fi
  case $arg in
    --sign) pending=1; seen=$((seen + 1));;
    --sign=*) identity=${arg#--sign=}; seen=$((seen + 1));;
    --*) ;;
    -*s*)
      identity=${arg#-*s}
      if [ -z \"$identity\" ]; then pending=1; fi
      seen=$((seen + 1));;
  esac
done
if [ \"$seen\" != 0 ] && { [ \"$seen\" != 1 ] || [ \"$pending\" = 1 ] || [ \"$identity\" != - ]; }; then
";

pub(super) fn exec(executable: &Path, leading_args: &[&OsStr]) -> Vec<u8> {
    let mut out = b"exec ".to_vec();
    quote(&mut out, executable.as_os_str());
    for arg in leading_args {
        out.push(b' ');
        quote(&mut out, arg);
    }
    out.extend(b" \"$@\"\n");
    out
}

pub(super) fn quote(out: &mut Vec<u8>, value: &OsStr) {
    out.push(b'\'');
    for &byte in value.as_bytes() {
        if byte == b'\'' {
            out.extend(b"'\\''");
        } else {
            out.push(byte);
        }
    }
    out.push(b'\'');
}
