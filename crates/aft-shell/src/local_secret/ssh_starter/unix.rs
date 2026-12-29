use super::identity_args::{SSH_FLAGS, SSH_WITH_VALUE};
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
    name: &str,
    program: &str,
    option: &str,
    starts: &str,
    keys: &[KeyCopy],
) -> io::Result<()> {
    let script = script(name, program, option, starts, keys);
    crate::private_storage::write_executable(path, script.as_bytes())?;
    set_mode(path, 0o500)
}

/// A call that names its own list or configuration file keeps it, because the option
/// with the copy would win over that configuration file. The patterns may match too
/// much: then the program doesn't get the copy of the known servers.
///
/// For a jump host, ssh starts a second ssh without the copy, so a failure there says
/// nothing about the person's list. Such a start isn't counted in `starts`.
///
/// `exec` keeps the process id and makes the process the real program, which is what
/// AFT's agent checks.
pub(super) fn script(
    name: &str,
    program: &str,
    option: &str,
    starts: &str,
    keys: &[KeyCopy],
) -> String {
    let mut script = format!(
        "#!/bin/sh\n\
         _aft_own=\n\
         _aft_jump=\n\
         for _aft_argument do\n\
         case $_aft_argument in\n\
         -F*|-[!o-]*F*|*{own_list}*) _aft_own=1 ;;\n\
         -J*|-[!o-]*J*|*{jump}*) _aft_jump=1 ;;\n\
         esac\n\
         done\n",
        own_list = any_case("UserKnownHostsFile"),
        jump = any_case("ProxyJump"),
    );
    if let Some(rewrite) = identity_rewrite(name, keys) {
        script.push_str(&rewrite);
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

fn any_case(name: &str) -> String {
    name.chars()
        .map(|c| format!("[{}{}]", c.to_ascii_uppercase(), c.to_ascii_lowercase()))
        .collect()
}

fn identity_rewrite(name: &str, keys: &[KeyCopy]) -> Option<String> {
    if keys.is_empty() {
        return None;
    }
    let (flags, with_value) = match name {
        "ssh" => (SSH_FLAGS, SSH_WITH_VALUE),
        "scp" => ("12346ABCTdfOpqRrstv", "DFJMPSciloX"),
        "sftp" => ("1246AafhNpqrvC", "cDilosSbBFJPRX"),
        _ => return None,
    };
    // Only ssh starts a second option pass after the first operand (its host).
    let host_seen = if name == "ssh" { "" } else { "1" };
    let mut script = (0..keys.len())
        .map(|n| format!("_aft_key{n}=\n"))
        .collect::<String>();
    // `for` walks the original arguments while `shift` and `set` rebuild them.
    // Keeping each word quoted avoids serializing the arguments through text.
    script.push_str(&format!(
        "_aft_pending=\n\
         _aft_done=\n\
         _aft_host_seen={host_seen}\n\
         for _aft_argument do\n\
         shift\n\
         _aft_option=$_aft_pending\n\
         _aft_pending=\n\
         _aft_value=$_aft_argument\n\
         _aft_prefix=\n\
         if [ -z \"$_aft_done\" ] && [ -z \"$_aft_option\" ]; then\n\
         case $_aft_argument in\n\
         --) _aft_done=1 ;;\n\
         -|[!-]*|'')\n\
         if [ -n \"$_aft_host_seen\" ]; then _aft_done=1; fi\n\
         _aft_host_seen=1 ;;\n\
         -*)\n\
         _aft_flags=${{_aft_argument#-}}\n\
         while [ -n \"$_aft_flags\" ]; do\n\
         _aft_rest=${{_aft_flags#?}}\n\
         _aft_flag=${{_aft_flags%\"$_aft_rest\"}}\n\
         case $_aft_flag in\n\
         [{flags}]) _aft_flags=$_aft_rest ;;\n\
         [{with_value}])\n\
         if [ -n \"$_aft_rest\" ]; then\n\
         _aft_option=$_aft_flag\n\
         _aft_value=$_aft_rest\n\
         _aft_prefix=${{_aft_argument%\"$_aft_rest\"}}\n\
         else\n\
         _aft_pending=$_aft_flag\n\
         fi\n\
         break ;;\n\
         *) _aft_done=1; break ;;\n\
         esac\n\
         done ;;\n\
         esac\n\
         fi\n\
         case $_aft_option in\n\
         i) case $_aft_value in\n"
    ));
    for key in keys {
        let home = format!("~/.ssh/{}", key.name);
        script.push_str(&format!(
            "{}|{}|{}|{}) _aft_argument=$_aft_prefix{} ;;\n",
            quote(&key.original),
            quote(&format!("{}.pub", key.original)),
            quote(&home),
            quote(&format!("{home}.pub")),
            quote(&key.argument),
        ));
    }
    // Only a path in the real home can be replaced. Keep the existing extra
    // copy for aliases and for IdentityFile, which doesn't warn on missing files.
    script.push_str("*)\n");
    for (number, key) in keys.iter().enumerate() {
        let file = format!(".ssh/{}", key.name);
        script.push_str(&format!(
            "case $_aft_value in *{}|*{}) _aft_key{number}=1 ;; esac\n",
            quote(&file),
            quote(&format!("{file}.pub")),
        ));
    }
    script.push_str(";; esac ;;\no)\n");
    let identity = any_case("IdentityFile");
    for (number, key) in keys.iter().enumerate() {
        let file = format!(".ssh/{}", key.name);
        script.push_str(&format!(
            "case $_aft_value in {identity}[!A-Za-z]*{}|{identity}[!A-Za-z]*{}) _aft_key{number}=1 ;; esac\n",
            quote(&file),
            quote(&format!("{file}.pub")),
        ));
    }
    script.push_str(";; esac\nset -- \"$@\" \"$_aft_argument\"\ndone\n");
    for (number, key) in keys.iter().enumerate().rev() {
        script.push_str(&format!(
            "[ \"$_aft_key{number}\" ] && set -- -i {} \"$@\"\n",
            quote(&key.prepended)
        ));
    }
    Some(script)
}

pub(super) fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}
