use super::{check_commands, word, Delegation, Known, Words};
use crate::bash_permissions::indirect::literal_options;

pub(super) fn check(args: Words<'_>, result: &mut Delegation) -> Known<()> {
    let Some((_, mut tail)) = args
        .split_first()
        .filter(|(first, _)| first.as_deref() == Some("exec"))
    else {
        return check_commands(args, &[&["images"], &["ps"], &["compose", "ps"]]);
    };

    // Docker stops parsing exec options at the container name. Environment
    // options are not modeled: they can change which executable runs, and
    // --env-file also reads a path on the client.
    literal_options(
        &mut tail,
        "dit",
        "uw",
        &["detach", "interactive", "tty"],
        &["user", "workdir"],
    )?;
    let container = word(tail, 0)?;
    let argv = &tail[1..];
    if container.is_empty()
        || container.starts_with('-')
        || argv.iter().any(|arg| arg.as_deref().is_none())
    {
        return Err(());
    }
    result.executable_argv(argv, false)?;
    result.mark_remote();
    Ok(())
}
