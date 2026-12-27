use super::KeyCopy;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub(super) fn executable(folder: &Path, name: &str) -> PathBuf {
    folder.join(name)
}

pub(super) fn program_text(path: &Path) -> Option<String> {
    Some(path.to_str()?.to_owned())
}

pub(super) fn program_files(path: &Path) -> [PathBuf; 1] {
    [path.to_path_buf()]
}

pub(super) fn write_data(path: &Path, data: &str) -> io::Result<()> {
    crate::private_storage::write(path, data)?;
    set_mode(path, 0o400)
}

pub(super) fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

pub(super) fn install(
    path: &Path,
    program: &str,
    option: &str,
    starts: &str,
    keys: &[KeyCopy],
) -> io::Result<()> {
    let script = script(program, option, starts, keys);
    crate::private_storage::write_executable(path, script.as_bytes())?;
    set_mode(path, 0o500)
}

/// ssh's options without and with a value. scp and sftp use some of them differently,
/// which can only make the starter overlook a key.
const FLAGS: &str = "46AaCfGgKkMNnqsTtVvXxYy";
const WITH_VALUE: &str = "BbcDEeFIiJLlmOoPpQRSWw";

/// A call that names its own list or configuration file keeps it, because the option
/// with the copy would win over that configuration file. The patterns may match too
/// much: then the program doesn't get the copy of the known servers.
///
/// For a jump host, ssh starts a second ssh without the copy, so a failure there says
/// nothing about the person's list. Such a start isn't counted in `starts`.
///
/// An `-i` doesn't replace the `IdentityFile` lines of a configuration file, so every
/// call gets the copies of its `keys`.
///
/// `exec` keeps the process id and makes the process the real program, which is what
/// AFT's agent checks.
pub(super) fn script(program: &str, option: &str, starts: &str, keys: &[KeyCopy]) -> String {
    let any_case = |name: &str| {
        name.chars()
            .map(|c| format!("[{}{}]", c.to_ascii_uppercase(), c.to_ascii_lowercase()))
            .collect::<String>()
    };
    let mut script = format!(
        "#!/bin/sh\n\
         _aft_own=\n\
         _aft_jump=\n\
         {init}\
         for _aft_argument do\n\
         case $_aft_argument in\n\
         -F*|-[!o-]*F*|*{own_list}*) _aft_own=1 ;;\n\
         -J*|-[!o-]*J*|*{jump}*) _aft_jump=1 ;;\n\
         esac\n",
        init = if keys.is_empty() {
            String::new()
        } else {
            let keys = (0..keys.len()).map(|n| format!("_aft_key{n}=\n"));
            keys.collect::<String>() + "_aft_option=\n_aft_operands=\n"
        },
        own_list = any_case("UserKnownHostsFile"),
        jump = any_case("ProxyJump"),
    );
    if !keys.is_empty() {
        // Join an option with its value. After the server's name comes the remote
        // command, whose options are not ssh's.
        script.push_str(&format!(
            "case $_aft_option in\n\
             -[{WITH_VALUE}]|-[{FLAGS}]*[{WITH_VALUE}])\n\
             _aft_word=$_aft_option$_aft_argument\n\
             _aft_option= ;;\n\
             *)\n\
             _aft_word=$_aft_argument\n\
             _aft_option=$_aft_argument\n\
             case $_aft_argument in\n\
             -*) ;;\n\
             *) _aft_operands=.$_aft_operands ;;\n\
             esac ;;\n\
             esac\n\
             case $_aft_operands in ..*) continue ;; esac\n"
        ));
    }
    let identity = any_case("IdentityFile");
    for (number, key) in keys.iter().enumerate() {
        let private = quote(&format!(".ssh/{}", key.name));
        let public = quote(&format!(".ssh/{}.pub", key.name));
        let patterns = [private, public]
            .iter()
            .flat_map(|file| {
                [
                    format!("-i*{file}"),
                    format!("-[{FLAGS}]*i*{file}"),
                    format!("-o{identity}[!A-Za-z]*{file}"),
                ]
            })
            .collect::<Vec<_>>()
            .join("|");
        script.push_str(&format!(
            "case $_aft_word in {patterns}) _aft_key{number}=1 ;; esac\n"
        ));
    }
    script.push_str("done\n");
    // The last one added is the first argument.
    for (number, key) in keys.iter().enumerate().rev() {
        script.push_str(&format!(
            "[ \"$_aft_key{number}\" ] && set -- -i {} \"$@\"\n",
            quote(&key.argument)
        ));
    }
    script.push_str(&format!(
        "[ \"$_aft_own\" ] && exec {program} \"$@\"\n\
         [ \"$_aft_jump\" ] || printf . 2>/dev/null >>{starts}\n\
         exec {program} -o {option} \"$@\"\n",
        program = quote(program),
        starts = quote(starts),
        option = quote(option),
    ));
    script
}

pub(super) fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}
